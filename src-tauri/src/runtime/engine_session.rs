use super::display_recovery::ConflictingReadback;
use super::*;

enum EngineUpdate {
    Connected(CancellationToken),
    Disconnected,
    Transition(std::time::Instant, Transition, CancellationToken),
}

fn reconnect_target(
    read: &Result<String>,
    confirmed: Option<&str>,
) -> Option<(String, &'static str)> {
    match read {
        Ok(source) => Some((source.clone(), "primaryReadback")),
        Err(error) if error.is::<ConflictingReadback>() => None,
        Err(_) => confirmed.map(|source| (source.to_owned(), "lastConfirmed")),
    }
}

impl Runtime {
    pub(super) async fn start_engine(
        self: &Arc<Self>,
        link: &Arc<Link>,
        peer: &Identity,
        address: std::net::IpAddr,
    ) -> Result<()> {
        let _lifecycle = self.start_stop.lock().await;
        let mut guard = self.engine.lock().await;
        ensure!(self.current(link), "共享会话已结束");
        ensure!(guard.is_none(), "上一份引擎尚未退出");
        let (mut c, dir, id) = {
            let i = self.inner.lock().await;
            (
                i.state.config.clone(),
                i.store.directory.clone(),
                i.state.device_id.clone(),
            )
        };
        if c.role == "client" {
            c.shortcut = peer.shortcut.clone();
            c.modifier_mapping = peer.modifier_mapping;
            c.clipboard = peer.clipboard;
            c.clipboard_megabytes = peer.clipboard_megabytes;
            c.deskflow_port = peer.deskflow_port;
            c.layout_side = peer.layout_side.clone();
            c.cross_screen_video = peer.cross_screen_video.clone();
        }
        let c = engine::session_mouse_config(&c, peer);
        let settings = engine::prepare(&c, &id, peer, &dir, &address.to_string())?;
        let binary = self.binary(&c)?;
        let (tx, mut rx) = mpsc::channel(64);
        let (updates, mut changes) = mpsc::channel(32);
        let starting_at = std::time::Instant::now();
        let launch_mode = if cfg!(windows) && c.windows_secure_input && c.role == "client" {
            "windowsService"
        } else {
            "userProcess"
        };
        self.trace(
            "engine.startRequested",
            json!({"launchMode":launch_mode,"session":link.id}),
        )
        .await;
        #[cfg(windows)]
        let engine = if c.windows_secure_input && c.role == "client" {
            ensure!(c.deskflow_path.is_empty(), "安全桌面模式仅支持内置引擎");
            engine::assert_no_running_engine(&dir).await?;
            crate::windows_service::start(
                crate::windows_service::Launch {
                    protocol: crate::windows_service::PROTOCOL,
                    version: env!("CARGO_PKG_VERSION").into(),
                    local: uuid::Uuid::parse_str(&id)?,
                    host: peer.id,
                    address,
                    port: c.deskflow_port,
                    certificate: std::fs::read_to_string(dir.join("identity.pem"))?,
                    fingerprint: peer.fingerprint.clone(),
                    swap_modifiers: c.modifier_mapping.swaps_between(&peer.platform, "win32"),
                },
                tx,
            )
            .await?
        } else {
            Engine::start(binary.clone(), &c, &settings, &dir, tx).await?
        };
        #[cfg(not(windows))]
        let engine = Engine::start(binary.clone(), &c, &settings, &dir, tx).await?;
        self.trace("engine.started", json!({"pid":engine.pid(),"guardianPid":engine.guardian_pid(),"parentPid":std::process::id(),"binary":binary,"launchMode":launch_mode,"startupElapsedMs":starting_at.elapsed().as_millis(),"session":link.id,"version":env!("CARGO_PKG_VERSION")})).await;
        *guard = Some(engine);
        {
            let mut i = self.inner.lock().await;
            if self.current(link) {
                i.state.engine = "starting".into();
            }
        }
        self.publish();
        drop(guard);
        let this = self.clone();
        let context = link.clone();
        tokio::spawn(async move {
            while let Some(update) = changes.recv().await {
                if !this.current(&context) {
                    break;
                }
                match update {
                    EngineUpdate::Connected(connection) => {
                        if !connection.is_cancelled()
                            && this.update_engine_connection(&context, true).await
                        {
                            let runtime = this.clone();
                            let link = context.clone();
                            tokio::spawn(async move {
                                runtime.restore_input_to_display(&link, &connection).await;
                            });
                        }
                    }
                    EngineUpdate::Disconnected => {
                        this.update_engine_connection(&context, false).await;
                    }
                    EngineUpdate::Transition(received, change, connection) => {
                        if !connection.is_cancelled() {
                            this.observe_transition_at(&context, change, received).await;
                        }
                    }
                }
            }
        });
        let this = self.clone();
        let context = link.clone();
        let expected = peer.fingerprint.clone();
        let host = c.role == "host";
        tokio::spawn(async move {
            let mut connection: Option<CancellationToken> = None;
            while let Some(event) = rx.recv().await {
                if !this.current(&context) {
                    break;
                }
                match event {
                    engine::Event::ShortcutPressed(provider) => {
                        if this.switch_protection.busy() {
                            this.trace("switch.suppressed", json!({"entry":"nativeShortcut"}))
                                .await;
                            continue;
                        }
                        let runtime = this.clone();
                        let session = context.clone();
                        let received = std::time::Instant::now();
                        tokio::spawn(async move {
                            if let Err(error) = runtime
                                .native_switch_shortcut_at(&session, &provider, received)
                                .await
                            {
                                runtime.log("error", &format!("{error:#}")).await;
                            }
                        });
                    }
                    engine::Event::Ipc(line) => {
                        if line == "observerDisconnected" {
                            this.log("error", "引擎状态通道已断开，已停止本次共享")
                                .await;
                            context.session.close();
                            break;
                        }
                        if let Some(actual) = line.strip_prefix("peerFingerprint=") {
                            if actual.replace(':', "").to_lowercase() != expected {
                                this.log("error", "引擎连接证书与配对身份不一致，已停止共享")
                                    .await;
                                context.session.close();
                                break;
                            }
                        }
                        let update = if line == "connectionState=Connected" && connection.is_none()
                        {
                            let token = CancellationToken::new();
                            connection = Some(token.clone());
                            Some(EngineUpdate::Connected(token))
                        } else if line.starts_with("connectionState=")
                            && line != "connectionState=Connected"
                        {
                            connection.take().map(|token| {
                                token.cancel();
                                EngineUpdate::Disconnected
                            })
                        } else {
                            None
                        };
                        if let Some(update) = update {
                            if updates.try_send(update).is_err() {
                                context.session.close();
                                break;
                            }
                        }
                        this.trace("engine.ipc", json!({"line":line})).await;
                    }
                    engine::Event::Output(line) => {
                        let lower = line.to_lowercase();
                        // Keep input-capture lifecycle evidence without logging
                        // ordinary keystrokes or publishing every engine line.
                        if lower.contains("quartz event tap") || lower.contains("hotkey") {
                            this.trace("engine.inputDiagnostic", json!({"line":line}))
                                .await;
                        }
                        if lower.contains("fingerprint does not match")
                            || lower.contains("failed to verify") && lower.contains("fingerprint")
                        {
                            this.log("error", "引擎证书校验失败，已停止共享").await;
                            context.session.close();
                            break;
                        }
                        if let Some(token) = connection.as_ref().filter(|_| host) {
                            if let Some(change) = parse_transition(&line) {
                                let _ = this.observed.send((context.id, change.clone()));
                                if updates
                                    .try_send(EngineUpdate::Transition(
                                        std::time::Instant::now(),
                                        change,
                                        token.clone(),
                                    ))
                                    .is_err()
                                {
                                    context.session.close();
                                    break;
                                }
                            }
                        }
                        if (lower.contains("failed")
                            || lower.contains("cannot")
                            || lower.contains("error"))
                            && !lower.contains("screenbridge-probe")
                        {
                            this.diagnostic_line(&line).await;
                        }
                    }
                    engine::Event::Exited(reason) => {
                        {
                            let mut i = this.inner.lock().await;
                            if this.current(&context) {
                                i.state.engine = "error".into();
                            }
                        }
                        this.log("error", &format!("键鼠引擎已退出：{reason}"))
                            .await;
                        context.session.close();
                        break;
                    }
                }
            }
            if let Some(token) = connection {
                token.cancel();
            }
        });
        let this = self.clone();
        let context = link.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(25)).await;
            if this.current(&context) && this.snapshot().await.engine != "ready" {
                this.log("error", "引擎连接超时，请检查两端权限、端口和诊断日志")
                    .await;
                context.session.close();
            }
        });
        Ok(())
    }
    async fn update_engine_connection(&self, link: &Link, connected: bool) -> bool {
        let (host, reconnect) = {
            let mut i = self.inner.lock().await;
            if !self.current(link) {
                return false;
            }
            let host = i.state.config.role == "host";
            let reconnect = host && connected && i.input_connected_before;
            if connected {
                i.input_connected_before = true;
                i.state.engine = "ready".into();
            } else {
                i.state.engine = "starting".into();
                if host {
                    // Deskflow returns capture to the primary screen on disconnect.
                    // Drop the receiver ownership before accepting new transitions.
                    i.state.active_device_id = Some(i.state.device_id.clone());
                }
            }
            (host, reconnect)
        };
        if host {
            self.publish_control(link, None).await;
        } else {
            self.publish();
        }
        reconnect
    }

    async fn restore_input_to_display(&self, link: &Arc<Link>, connection: &CancellationToken) {
        // An explicit operation already in progress takes precedence.
        let Ok(_command) = self.commands.try_lock() else {
            return;
        };
        let s = self.snapshot().await;
        if !self.current(link)
            || s.config.display_method != DisplayMethod::Ddc
            || s.active_device_id.as_deref() != Some(&s.device_id)
        {
            return;
        }
        let Ok(permit) = self.switch_protection.enter(None) else {
            return;
        };
        let read = tokio::select! {
            biased;
            _ = connection.cancelled() => return,
            _ = link.session.closed.cancelled() => return,
            result = tokio::time::timeout(Duration::from_secs(5), self.query_ddc_source(link, true)) =>
                result.unwrap_or_else(|_| Err(anyhow::anyhow!("读取主显示器输入源超时"))),
        };
        let choice = {
            let mut i = self.inner.lock().await;
            if !self.current(link) || connection.is_cancelled() || i.state.engine != "ready" {
                return;
            }
            match &read {
                Ok(source) => i.confirmed_primary_source = Some(source.clone()),
                Err(error) if error.is::<ConflictingReadback>() => {
                    i.confirmed_primary_source = None
                }
                Err(_) => {}
            }
            reconnect_target(&read, i.confirmed_primary_source.as_deref())
        };
        let Some((target, evidence)) = choice else {
            self.trace(
                "input.reconnectSourceUnknown",
                json!({"session":link.id,"error":read.err().map(|e|e.to_string())}),
            )
            .await;
            return;
        };
        if target == s.device_id || !s.peer.as_ref().is_some_and(|peer| peer.id == target) {
            return;
        }

        // Reuse the input acknowledgement path. Mark the expected transition as
        // explicit so the normal observer cannot follow it with a video write.
        permit.target(&target);
        self.command_pending.store(true, Ordering::Release);
        let result = self
            .keyboard_switch_on(link, target.clone(), None, Some(connection))
            .await;
        self.command_pending.store(false, Ordering::Release);
        self.publish_control(link, None).await;
        self.trace(
            "input.reconnectCompleted",
            json!({"session":link.id,"target":target,"source":evidence,
                "engineConfirmed":result.is_ok(),"error":result.err().map(|e|e.to_string())}),
        )
        .await;
    }

    #[cfg(test)]
    pub(super) async fn native_switch_shortcut(
        &self,
        link: &Arc<Link>,
        provider: &str,
    ) -> Result<()> {
        self.native_switch_shortcut_at(link, provider, std::time::Instant::now())
            .await
    }

    async fn native_switch_shortcut_at(
        &self,
        link: &Arc<Link>,
        provider: &str,
        received: std::time::Instant,
    ) -> Result<()> {
        let s = self.snapshot().await;
        let eligible = self.current(link)
            && s.connected
            && s.engine == "ready"
            && s.config.role == "host"
            && s.device_id == provider
            && (s
                .session_layout
                .as_ref()
                .is_some_and(|l| l.video == "manual")
                || keep_mode(&s));
        self.trace("shortcut.pressed", json!({"backend":"deskflowNative","active":s.active_device_id,"role":s.config.role,"eligible":eligible,"session":link.id})).await;
        if eligible && !self.switch_protection.blocks(received) {
            self.command_switch_target(link, None).await?;
        }
        Ok(())
    }
    pub(super) async fn diagnostic_line(&self, line: &str) {
        let mut i = self.inner.lock().await;
        let now = std::time::Instant::now();
        if let Some((last, count, when)) = &mut i.diagnostic_line {
            if last == line && now.duration_since(*when) < Duration::from_secs(5) {
                *count += 1;
                return;
            }
            let summary = (*count > 1).then(|| json!({"line":last,"count":count}));
            if let Some(summary) = summary {
                let _ = i.diagnostics.record("engine.repeated", summary);
            }
        }
        i.diagnostic_line = Some((line.into(), 1, now));
        drop(i);
        // Deskflow retries connection warnings itself. Keep their evidence in
        // activity while the existing startup timeout handles persistent failure.
        let level = if line
            .to_ascii_lowercase()
            .contains("warning: failed to connect to server:")
        {
            "info"
        } else {
            "error"
        };
        self.log(level, line).await;
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn connection_retry_warnings_keep_diagnostics_without_raising_a_runtime_failure() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = super::super::pointer_bridge::tests::fixture(directory.path(), "client");
        for reason in ["Connection refused", "server is not responding"] {
            let line =
                format!("[2026-11-11T13:59:34.042] WARNING: failed to connect to server: {reason}");
            runtime.diagnostic_line(&line).await;
            let state = runtime.snapshot().await;
            assert!(state.last_error.is_none());
            assert_eq!(state.logs[0].level, "info");
            assert_eq!(state.logs[0].message, line);
        }
        runtime.log("error", "显示输出恢复失败").await;
        runtime
            .diagnostic_line("WARNING: failed to connect to server: Connection refused")
            .await;
        assert_eq!(
            runtime.snapshot().await.last_error.as_deref(),
            Some("显示输出恢复失败")
        );
        let fatal = "ERROR: failed to connect to server: certificate rejected";
        runtime.diagnostic_line(fatal).await;
        assert_eq!(runtime.snapshot().await.last_error.as_deref(), Some(fatal));
    }

    #[tokio::test]
    async fn reconnect_uses_primary_readback_or_confirmed_history_and_never_writes_video() {
        use super::super::pointer_bridge::tests::{attach_with_requests, fixture};

        // 1 and 3 are receiver and provider primary inputs. The second display
        // deliberately disagrees with the primary when the primary shows receiver.
        for (input, remote_input, previous, transfer, confirm) in [
            ("1", None, None, true, true),
            ("3", None, Some("receiver"), false, false),
            ("", Some("receiver"), None, true, true),
            ("", None, Some("receiver"), true, true),
            ("", None, None, false, false),
            ("3", Some("receiver"), Some("receiver"), false, false),
            ("1", None, None, true, false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let runtime = fixture(directory.path(), "host");
            let provider = runtime.snapshot().await.device_id;
            {
                let mut i = runtime.inner.lock().await;
                i.state.config.display_id = "primary".into();
                i.state.config.local_input = Some(3);
                i.state.config.peer_input = Some(1);
                i.state.config.second_display = Some(crate::model::SecondDisplay {
                    display_id: "second".into(),
                    local_input: 18,
                    peer_input: 15,
                    auto_source: None,
                });
                i.state.peer = Some(Peer {
                    id: "receiver".into(),
                    name: "Receiver".into(),
                    platform: "darwin".into(),
                    fingerprint: "a".repeat(64),
                    file_transfer: false,
                    lock_control: false,
                    input_configured: true,
                    retained_display: false,
                    modifier_mapping: ModifierMapping::Common,
                });
                i.state.active_device_id = Some("receiver".into());
                i.state.display_device_id = None;
                i.state.display_status = "uncertain".into();
                i.confirmed_primary_source = previous.map(str::to_owned);
            }
            let native = runtime.platform.resources.join("native/bin");
            std::fs::create_dir_all(&native).unwrap();
            let ddc = native.join("m1ddc");
            let hotkey = native.join("mac-hotkey");
            for (path, script) in [
                (&ddc, format!("#!/bin/sh\necho \"$*\" >> \"$0.calls\"\nif [ \"$2\" = second ]; then echo 18; else echo '{input}'; fi\n")),
                (&hotkey, "#!/bin/sh\necho \"$*\" >> \"$0.calls\"\necho sent\n".to_owned()),
            ] {
                std::fs::write(path, script).unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let (remote, mut requests) = attach_with_requests(&runtime).await;
            let link = runtime.link.lock().await.clone().unwrap();
            let remote_task = tokio::spawn(async move {
                while let Some(message) = requests.recv().await {
                    if let Incoming::Request { id, method, .. } = message {
                        assert_eq!(method, "get-primary-input-source");
                        remote.reply(id, Ok(json!(remote_input))).await.unwrap();
                    }
                }
            });

            assert!(!runtime.update_engine_connection(&link, true).await);
            assert!(!runtime.update_engine_connection(&link, false).await);
            let disconnected = runtime.snapshot().await;
            assert_eq!(
                disconnected.active_device_id.as_deref(),
                Some(provider.as_str())
            );
            assert_eq!(disconnected.engine, "starting");
            assert!(runtime.update_engine_connection(&link, true).await);
            let connection = CancellationToken::new();
            let routing = runtime.restore_input_to_display(&link, &connection);
            let marker = hotkey.with_extension("calls");
            let observe = async {
                if transfer {
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while !marker.exists() {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .unwrap();
                    assert_eq!(
                        runtime.snapshot().await.active_device_id.as_deref(),
                        Some(provider.as_str())
                    );
                    if !confirm {
                        connection.cancel();
                        return;
                    }
                    runtime
                        .observe_transition(
                            &link,
                            Transition {
                                from: provider.clone(),
                                to: "receiver".into(),
                                position: None,
                            },
                        )
                        .await;
                }
            };
            tokio::join!(routing, observe);
            let state = runtime.snapshot().await;
            assert_eq!(
                state.active_device_id.as_deref(),
                Some(if confirm {
                    "receiver"
                } else {
                    provider.as_str()
                })
            );
            assert_eq!(state.display_device_id, None);
            assert_eq!(
                std::fs::read_to_string(ddc.with_extension("calls")).unwrap(),
                "display primary get input\n"
            );
            assert_eq!(marker.exists(), transfer);
            if transfer {
                assert_eq!(std::fs::read_to_string(marker).unwrap(), "peer\n");
            }
            assert!(!runtime.switch_protection.busy());
            assert!(!runtime.command_pending.load(Ordering::Acquire));
            assert_eq!(runtime.keyboard_pending.load(Ordering::Acquire), 0);
            assert!(state.last_error.is_none());
            link.session.close();
            remote_task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn provider_native_shortcut_round_trips_without_receiver_callbacks_and_rejects_stale_events(
    ) {
        for mode in ["manual", "keep"] {
            let directory = tempfile::tempdir().unwrap();
            let runtime = super::super::pointer_bridge::tests::fixture(directory.path(), "host");
            let local = runtime.snapshot().await.device_id;
            {
                let mut i = runtime.inner.lock().await;
                i.state.engine = "ready".into();
                i.state.session_layout = Some(Layout {
                    host_side: "left".into(),
                    video: mode.into(),
                });
                i.state.config.cross_screen_video = mode.into();
                i.state.config.display_id = "external".into();
                i.state.config.local_input = Some(3);
                i.state.config.peer_input = Some(1);
                i.state.active_device_id = Some(local.clone());
                i.state.display_device_id = Some(local.clone());
                i.state.peer = Some(Peer {
                    id: "receiver".into(),
                    name: "Receiver".into(),
                    platform: "darwin".into(),
                    fingerprint: "a".repeat(64),
                    file_transfer: false,
                    lock_control: false,
                    input_configured: true,
                    retained_display: true,
                    modifier_mapping: ModifierMapping::Common,
                });
            }
            let native = runtime.platform.resources.join("native/bin");
            std::fs::create_dir_all(&native).unwrap();
            let input = native.join("mac-hotkey");
            let ddc = native.join("m1ddc");
            for (file, script) in [
                (&input, "#!/bin/sh\ncase \"$1\" in host|peer) echo \"$1\" >> \"$0.calls\"; echo sent ;; *) exit 9 ;; esac\n"),
                (&ddc, "#!/bin/sh\ntest \"$3\" = set || exit 9\necho \"$5\" >> \"$0.calls\"\n"),
            ] {
                std::fs::write(file, script).unwrap();
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let (remote, mut requests) =
                super::super::pointer_bridge::tests::attach_with_requests(&runtime).await;
            let link = runtime.link.lock().await.clone().unwrap();
            let replying = remote.clone();
            let writes = Arc::new(AtomicU64::new(0));
            let count = writes.clone();
            let provider = local.clone();
            let receiver = tokio::spawn(async move {
                while let Some(event) = requests.recv().await {
                    if let Incoming::Request {
                        id,
                        method,
                        payload,
                    } = event
                    {
                        assert_eq!(
                            method, "set-input",
                            "The receiver must not be asked to detect or relay the shortcut"
                        );
                        let next = count.fetch_add(1, Ordering::AcqRel);
                        assert_eq!(
                            payload,
                            json!(if next % 2 == 0 { "receiver" } else { &provider })
                        );
                        replying.reply(id, Ok(json!(true))).await.unwrap();
                    }
                }
            });
            runtime
                .native_switch_shortcut(&link, "wrong-provider")
                .await
                .unwrap();
            assert!(!input.with_extension("calls").exists());
            for step in 0..8 {
                let target = if step % 2 == 0 {
                    "receiver".to_owned()
                } else {
                    local.clone()
                };
                let rt = runtime.clone();
                let context = link.clone();
                let calls = input.with_extension("calls");
                let to = target.clone();
                let observation = tokio::spawn(async move {
                    tokio::time::timeout(Duration::from_secs(3), async {
                        while std::fs::read_to_string(&calls)
                            .unwrap_or_default()
                            .lines()
                            .count()
                            <= step
                        {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .unwrap();
                    let from = rt.snapshot().await.active_device_id.unwrap();
                    rt.observe_transition(
                        &context,
                        Transition {
                            from,
                            to,
                            position: None,
                        },
                    )
                    .await;
                });
                runtime.native_switch_shortcut(&link, &local).await.unwrap();
                observation.await.unwrap();
                let s = runtime.snapshot().await;
                assert_eq!(s.active_device_id.as_deref(), Some(target.as_str()));
                assert_eq!(s.display_device_id.as_deref(), Some(target.as_str()));
                assert!(!runtime.command_pending.load(Ordering::Acquire));
            }
            link.session.close();
            runtime.native_switch_shortcut(&link, &local).await.unwrap();
            assert_eq!(writes.load(Ordering::Acquire), 8);
            assert_eq!(
                std::fs::read_to_string(input.with_extension("calls"))
                    .unwrap()
                    .lines()
                    .count(),
                8
            );
            assert_eq!(
                std::fs::read_to_string(ddc.with_extension("calls"))
                    .unwrap()
                    .lines()
                    .count(),
                8
            );
            remote.close();
            receiver.await.unwrap();
        }
    }
}
