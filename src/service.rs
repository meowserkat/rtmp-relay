//! Windows service support.
//!
//!   rtmp-relay.exe install [config.toml]   install + start the "RTMP Relay" service (auto-start with Windows)
//!   rtmp-relay.exe uninstall               stop + remove it
//!   rtmp-relay.exe start | stop | status
//!   rtmp-relay.exe service <config.toml>   used by Windows itself to run the service
//!
//! The service runs as the low-privilege built-in "Local Service" account, restarts automatically if it
//! fails, and writes its log to rtmp-relay.log in the data folder (there is no console window).

#[cfg(not(windows))]
mod imp {
    use std::path::PathBuf;

    fn unsupported() -> anyhow::Result<()> {
        anyhow::bail!("Windows service commands are only available on Windows")
    }
    pub fn run_as_service(_config: PathBuf) -> anyhow::Result<()> {
        unsupported()
    }
    pub fn install(_config: Option<PathBuf>) -> anyhow::Result<()> {
        unsupported()
    }
    pub fn uninstall() -> anyhow::Result<()> {
        unsupported()
    }
    pub fn start() -> anyhow::Result<()> {
        unsupported()
    }
    pub fn stop() -> anyhow::Result<()> {
        unsupported()
    }
    pub fn status() -> anyhow::Result<()> {
        unsupported()
    }
}

#[cfg(windows)]
mod imp {
    use std::{
        ffi::{OsStr, OsString},
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::OnceLock,
        time::{Duration, Instant},
    };

    use anyhow::{anyhow, Context, Result};
    use windows_service::{
        define_windows_service, service_dispatcher,
        service::{
            ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
            ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo,
            ServiceStartType, ServiceState, ServiceStatus, ServiceType,
        },
        service_control_handler::{self, ServiceControlHandlerResult},
        service_manager::{ServiceManager, ServiceManagerAccess},
    };

    pub const SERVICE_NAME: &str = "RtmpRelay";
    const DISPLAY_NAME: &str = "RTMP Relay";
    const DESCRIPTION: &str = "Receives streams from OBS over RTMP and rebroadcasts them to web browsers (rtmp-relay).";
    /// Built-in low-privilege account. Its SID (used for folder permissions) is the same on every language of Windows.
    const SERVICE_ACCOUNT: &str = r"NT AUTHORITY\LocalService";
    const SERVICE_ACCOUNT_SID: &str = "*S-1-5-19";
    const FIREWALL_RULE: &str = "RTMP Relay";

    /// Config path handed from `run_as_service` to the service entry point.
    static CONFIG: OnceLock<PathBuf> = OnceLock::new();

    define_windows_service!(ffi_service_main, service_main);

    // ---------- running as a service ----------

    pub fn run_as_service(config: PathBuf) -> Result<()> {
        let _ = CONFIG.set(config);
        service_dispatcher::start(SERVICE_NAME, ffi_service_main).context(
            "this command is used by Windows to start the service. To run rtmp-relay in a console, start it without arguments",
        )?;
        Ok(())
    }

    fn service_main(_arguments: Vec<OsString>) {
        if let Err(e) = run_service() {
            tracing::error!("service failed: {e:#}");
        }
    }

    fn run_service() -> Result<()> {
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let handle = service_control_handler::register(SERVICE_NAME, move |event| match event {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = stop_tx.send(true);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        })?;
        let set = |state: ServiceState, accept: ServiceControlAccept, code: u32, wait: Duration| {
            handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: state,
                controls_accepted: accept,
                exit_code: ServiceExitCode::Win32(code),
                checkpoint: 0,
                wait_hint: wait,
                process_id: None,
            })
        };

        set(ServiceState::StartPending, ServiceControlAccept::empty(), 0, Duration::from_secs(30))?;
        let config = CONFIG.get().cloned().ok_or_else(|| anyhow!("no config path given"))?;
        let config_file = crate::data_folder(Some(config))?;
        crate::init_tracing(true);
        tracing::info!(
            "service starting (v{}), data folder {}",
            env!("CARGO_PKG_VERSION"),
            std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default()
        );
        set(
            ServiceState::Running,
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            0,
            Duration::default(),
        )?;

        let result = crate::run_blocking(config_file, Some(stop_rx));
        match &result {
            Ok(()) => tracing::info!("service stopped"),
            Err(e) => tracing::error!("service stopped with an error: {e:#}"),
        }
        // A non-zero exit code makes Windows apply the restart-on-failure actions.
        set(
            ServiceState::Stopped,
            ServiceControlAccept::empty(),
            if result.is_ok() { 0 } else { 1 },
            Duration::default(),
        )?;
        Ok(())
    }

    // ---------- management commands ----------

    fn windows_code(e: &windows_service::Error) -> Option<i32> {
        std::error::Error::source(e).and_then(|s| s.downcast_ref::<std::io::Error>()).and_then(|io| io.raw_os_error())
    }

    /// The old service is only gone once every program looking at it (e.g. services.msc) lets go of it.
    const MARKED_FOR_DELETE: i32 = 1072;

    /// Turn common Windows errors into plain instructions.
    fn explain(e: windows_service::Error) -> anyhow::Error {
        match windows_code(&e) {
            Some(5) => anyhow!(
                "Access denied. Run this from a Command Prompt or PowerShell opened with \"Run as administrator\" \
                 (or use install-service.bat, which asks for it)."
            ),
            Some(1060) => anyhow!("The RTMP Relay service is not installed. Run: rtmp-relay.exe install"),
            Some(MARKED_FOR_DELETE) => anyhow!(
                "Windows is still removing the previous RTMP Relay service. Close the Services window and Task Manager, \
                 then try again (restart Windows if that doesn't help)."
            ),
            Some(1073) => anyhow!(
                "The RTMP Relay service is already installed, from another folder. Run uninstall-service.bat (or \
                 rtmp-relay.exe uninstall) in that folder first, then try again. To keep your settings, copy config.toml \
                 from that folder to the new settings folder."
            ),
            _ => anyhow::Error::new(e),
        }
    }

    fn manager(access: ServiceManagerAccess) -> Result<ServiceManager> {
        ServiceManager::local_computer(None::<&str>, access).map_err(explain)
    }

    fn open(access: ServiceAccess) -> Result<windows_service::service::Service> {
        manager(ServiceManagerAccess::CONNECT)?.open_service(SERVICE_NAME, access).map_err(explain)
    }

    fn restart_after(secs: u64) -> ServiceAction {
        ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(secs) }
    }

    pub fn install(config: Option<PathBuf>) -> Result<()> {
        let exe = std::env::current_exe()?;
        let (dir, file) = crate::resolve_config(config)?;
        let config_path = dir.join(&file);

        // Create the config now, in this console, so a generated admin password is shown to the person installing.
        std::fs::create_dir_all(&dir)?;
        std::env::set_current_dir(&dir)?;
        crate::load_or_create(&file)?;

        let manager = manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
        let info = ServiceInfo {
            name: OsString::from(SERVICE_NAME),
            display_name: OsString::from(DISPLAY_NAME),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: exe.clone(),
            launch_arguments: vec![OsString::from("service"), config_path.clone().into_os_string()],
            dependencies: vec![],
            account_name: Some(OsString::from(SERVICE_ACCOUNT)),
            account_password: None,
        };
        let access = ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS;
        let give_up = Instant::now() + Duration::from_secs(15);
        let service = loop {
            match manager.create_service(&info, access) {
                Err(e) if windows_code(&e) == Some(MARKED_FOR_DELETE) && Instant::now() < give_up => {
                    std::thread::sleep(Duration::from_millis(500));
                }
                r => break r.map_err(explain)?,
            }
        };
        service.set_description(DESCRIPTION)?;
        // Start shortly after boot, once networking is up.
        service.set_delayed_auto_start(true)?;
        // Restart automatically if it crashes or stops with an error.
        service.update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart_after(10), restart_after(30), restart_after(60)]),
        })?;
        service.set_failure_actions_on_non_crash_failures(true)?;

        secure_folder(&dir, &file);
        add_firewall_rule(&exe);

        service.start(&[] as &[&OsStr]).map_err(explain)?;
        wait_for(&service, ServiceState::Running, Duration::from_secs(20));
        println!();
        println!("Installed the \"{DISPLAY_NAME}\" Windows service.");
        println!("  Starts automatically with Windows, restarts itself if it fails.");
        println!("  Program:     {}", exe.display());
        println!("  Data folder: {}", dir.display());
        println!("  Log file:    {}", dir.join("rtmp-relay.log").display());
        println!("  Status:      {}", state_text(service.query_status()?.current_state));
        println!();
        println!("Manage it in services.msc, or with: rtmp-relay.exe start | stop | status | uninstall");
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        let service = open(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE)?;
        if service.query_status()?.current_state != ServiceState::Stopped {
            println!("Stopping the service...");
            let _ = service.stop();
            wait_for(&service, ServiceState::Stopped, Duration::from_secs(30));
        }
        service.delete().map_err(explain)?;
        if let Ok(exe) = std::env::current_exe() {
            remove_firewall_rule(&exe);
        }
        println!("Removed the \"{DISPLAY_NAME}\" service. Your config, certificate and logs were not touched.");
        Ok(())
    }

    pub fn start() -> Result<()> {
        let service = open(ServiceAccess::QUERY_STATUS | ServiceAccess::START)?;
        if service.query_status()?.current_state == ServiceState::Running {
            println!("Already running.");
            return Ok(());
        }
        service.start(&[] as &[&OsStr]).map_err(explain)?;
        wait_for(&service, ServiceState::Running, Duration::from_secs(20));
        println!("Service: {}", state_text(service.query_status()?.current_state));
        Ok(())
    }

    pub fn stop() -> Result<()> {
        let service = open(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)?;
        if service.query_status()?.current_state == ServiceState::Stopped {
            println!("Already stopped.");
            return Ok(());
        }
        service.stop().map_err(explain)?;
        wait_for(&service, ServiceState::Stopped, Duration::from_secs(30));
        println!("Service: {}", state_text(service.query_status()?.current_state));
        Ok(())
    }

    pub fn status() -> Result<()> {
        let service = open(ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG)?;
        let st = service.query_status()?;
        let cfg = service.query_config()?;
        println!("Service \"{DISPLAY_NAME}\" ({SERVICE_NAME}): {}", state_text(st.current_state));
        println!("  Start type: {:?}", cfg.start_type);
        println!("  Command:    {}", cfg.executable_path.display());
        Ok(())
    }

    fn state_text(s: ServiceState) -> &'static str {
        match s {
            ServiceState::Running => "running",
            ServiceState::Stopped => "stopped",
            ServiceState::StartPending => "starting",
            ServiceState::StopPending => "stopping",
            ServiceState::Paused => "paused",
            ServiceState::PausePending => "pausing",
            ServiceState::ContinuePending => "resuming",
        }
    }

    fn wait_for(service: &windows_service::service::Service, want: ServiceState, max: Duration) {
        let until = Instant::now() + max;
        while Instant::now() < until {
            match service.query_status() {
                Ok(s) if s.current_state == want => return,
                Ok(s) if want == ServiceState::Running && s.current_state == ServiceState::Stopped => return,
                Err(_) => return,
                _ => std::thread::sleep(Duration::from_millis(300)),
            }
        }
    }

    /// What rtmp-relay itself puts in its folder. Images are offline-image.* and logo.*.
    const OWN_FILES: &[&str] = &[
        "rtmp-relay.exe", "config.toml", "config.example.toml", "readme.md", "advanced.md", "changelog.md",
        "install-service.bat", "uninstall-service.bat", "tls", "viewers.log", "viewers.log.1", "rtmp-relay.log",
        "rtmp-relay.log.1", "install.log",
    ];

    fn is_own_file(name: &str, config: &str) -> bool {
        let name = name.to_ascii_lowercase();
        let name = name.strip_suffix(".tmp").unwrap_or(&name);
        OWN_FILES.contains(&name)
            || name.eq_ignore_ascii_case(config)
            || name.starts_with("offline-image.")
            || name.starts_with("logo.")
    }

    fn icacls(path: &Path, args: &[&str]) -> bool {
        Command::new("icacls")
            .arg(path)
            .args(args)
            .arg("/Q")
            .stdout(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Let the service account write in the data folder, and keep other users out: it holds the stream keys, and
    /// for the portable version the program too. A folder that also holds other things (Downloads, say) is left
    /// open, because locking it would take those away from their owner.
    fn secure_folder(dir: &Path, config: &Path) {
        let config = config.to_string_lossy();
        let only_ours = std::fs::read_dir(dir).is_ok_and(|mut entries| {
            entries.all(|e| e.is_ok_and(|e| is_own_file(&e.file_name().to_string_lossy(), &config)))
        });
        let service = format!("{SERVICE_ACCOUNT_SID}:(OI)(CI)M");
        let ok = if only_ours {
            // Administrators and SYSTEM by SID, so it works on every language of Windows.
            icacls(dir, &["/setowner", "*S-1-5-32-544", "/T", "/L", "/C"])
                && icacls(dir, &["/reset"])
                && icacls(dir, &["/inheritance:r", "/grant:r", "*S-1-5-32-544:(OI)(CI)F", "*S-1-5-18:(OI)(CI)F", &service])
                // What is inside then inherits from the folder.
                && icacls(&dir.join("*"), &["/reset", "/T", "/L", "/C"])
        } else {
            println!("Warning: {} holds other files too, so other users of this computer may be able to read your", dir.display());
            println!("  stream keys. Move rtmp-relay into a folder of its own and run install again.");
            icacls(dir, &["/grant", &service])
        };
        if !ok {
            println!("Warning: could not set the permissions of {}.", dir.display());
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn only_a_folder_of_our_own_files_is_locked() {
            for name in ["RTMP-Relay.exe", "README.md", "config.toml.tmp", "offline-image.png", "tls", "my.toml"] {
                assert!(super::is_own_file(name, "my.toml"), "{name}");
            }
            for name in ["photo.jpg", "Documents", "setup.exe", "rtmp-relay-portable.zip"] {
                assert!(!super::is_own_file(name, "config.toml"), "{name}");
            }
        }
    }

    /// Services don't trigger the "allow this app" firewall prompt, so add the rule here.
    fn add_firewall_rule(exe: &Path) {
        remove_firewall_rule(exe);
        let ok = Command::new("netsh")
            .args(["advfirewall", "firewall", "add", "rule", &format!("name={FIREWALL_RULE}")])
            .args(["dir=in", "action=allow", "enable=yes", "profile=any"])
            .arg(format!("program={}", exe.display()))
            .stdout(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            println!("Added Windows Firewall rule \"{FIREWALL_RULE}\" (incoming connections to rtmp-relay.exe).");
        } else {
            println!("Warning: could not add a Windows Firewall rule; allow rtmp-relay.exe or its ports manually.");
        }
    }

    fn remove_firewall_rule(exe: &Path) {
        let _ = Command::new("netsh")
            .args(["advfirewall", "firewall", "delete", "rule", &format!("name={FIREWALL_RULE}")])
            .arg(format!("program={}", exe.display()))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub use imp::*;
