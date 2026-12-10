mod config;

use calloop::{generic, timer};
use clap::{Parser, ValueEnum};
use hyprwire::client;
use hyprwire_protocols_sessiond::client::session_core::v1::session_core_v1;
use hyprwire_protocols_sessiond::client::session_core::v1::session_core_v1::{
    session_core_manager, session_core_user,
};
use hyprwire_protocols_sessiond::client::session_management::v2::session_management_v2;
use hyprwire_protocols_sessiond::client::session_management::v2::session_management_v2::{
    session_management_cgroup, session_management_session, session_manager,
};
use sessiond_shared::{logging, sd_notify};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::net;
use std::os::unix::process::CommandExt;
use std::{env, fs, io, mem, path, process, time};

#[derive(Parser)]
#[command(version, about = "Launch and supervise a per-user session hook")]
struct Cli {
    #[arg(
        long,
        value_name = "PATH",
        help = "Path to the TOML configuration file"
    )]
    config: Option<path::PathBuf>,
    #[arg(long, value_enum, default_value_t = LogTarget::Stderr)]
    log_target: LogTarget,
}

#[derive(Clone, Copy, ValueEnum)]
enum LogTarget {
    Stderr,
    Syslog,
}

struct Hook {
    uid: u32,
    user: session_core_user::SessionCoreUser,
    enabled: bool,
    restarts: u32,
    restart: Option<calloop::RegistrationToken>,
    state: HookState,
}

enum HookState {
    Stopped,
    WaitingForEnv {
        object: session_management_session::SessionManagementSession,
    },
    WaitingForCgroup {
        envs: BTreeMap<String, String>,
        object: session_management_session::SessionManagementSession,
        cgroup_object: session_management_cgroup::SessionManagementCgroup,
    },
    Running {
        token: Option<calloop::RegistrationToken>,
        object: session_management_session::SessionManagementSession,
        _cgroup_object: session_management_cgroup::SessionManagementCgroup,
        child: process::Child,
    },
    Stopping {
        child: process::Child,
    },
}

fn uid_range() -> io::Result<(u32, u32)> {
    let contents = fs::read_to_string("/etc/login.defs")?;
    let mut min = None;
    let mut max = None;

    for line in contents.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let mut fields = line.split_whitespace();

        match fields.next() {
            Some("UID_MIN") => min = fields.next().and_then(|v| v.parse().ok()),
            Some("UID_MAX") => max = fields.next().and_then(|v| v.parse().ok()),
            _ => {}
        }
    }

    match (min, max) {
        (Some(min), Some(max)) if min <= max => Ok((min, max)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "UID_MIN or UID_MAX missing or invalid in /etc/login.defs",
        )),
    }
}

struct SessiondHooks {
    config: config::Config,
    loop_handle: calloop::LoopHandle<'static, Self>,
    session_manager: Option<session_manager::SessionManager>,
    hooks: Vec<Hook>,
    state_path: path::PathBuf,
}

impl SessiondHooks {
    fn start_hook(&mut self, uid: u32) {
        let Some(hook) = self.hooks.iter_mut().find(|hook| hook.uid == uid) else {
            return;
        };
        if !hook.enabled || !matches!(hook.state, HookState::Stopped) {
            return;
        }
        if let Some(session_manager) = self.session_manager.as_ref()
            && let Some(session) = session_manager.send_create_session::<Self>(uid)
        {
            log::info!(uid; "creating user hook session");
            session.send_class(session_management_v2::SessionClass::Manager);
            hook.state = HookState::WaitingForEnv { object: session };
        }
    }

    fn stop_hook(&mut self, uid: u32) {
        let Some(hook) = self.hooks.iter_mut().find(|hook| hook.uid == uid) else {
            return;
        };
        if let Some(restart) = hook.restart.take() {
            self.loop_handle.remove(restart);
        }

        match mem::replace(&mut hook.state, HookState::Stopped) {
            HookState::Running { child, token, .. } => {
                log::info!(uid; "stopping user hook session");
                if let Some(token) = token {
                    self.loop_handle.remove(token);
                    let _ = fs::remove_file(self.state_path.join(uid.to_string()));
                }
                hook.state = HookState::Stopping { child };
            }
            HookState::Stopping { child } => {
                hook.state = HookState::Stopping { child };
            }
            _ => {}
        }
    }

    fn hook_exited(&mut self, uid: u32, status: process::ExitStatus) {
        let Some(hook) = self.hooks.iter_mut().find(|hook| hook.uid == uid) else {
            return;
        };
        match mem::replace(&mut hook.state, HookState::Stopped) {
            HookState::Stopping { .. } => {
                self.start_hook(uid);
                return;
            }
            HookState::Running {
                token: Some(token), ..
            } => {
                self.loop_handle.remove(token);
                let _ = fs::remove_file(self.state_path.join(uid.to_string()));
            }
            _ => {}
        }

        if !hook.enabled
            || matches!(
                (self.config.restart.on, status.success()),
                (config::RestartPolicy::Never, _) | (config::RestartPolicy::Failure, true)
            )
        {
            return;
        }

        let restart_delay = self.config.restart.delay;
        let restart = timer::Timer::from_duration(time::Duration::from_secs(restart_delay));
        match self
            .loop_handle
            .insert_source(restart, move |_, (), state| {
                if let Some(hook) = state.hooks.iter_mut().find(|hook| hook.uid == uid)
                    && hook.restart.take().is_some()
                    && hook.enabled
                    && matches!(hook.state, HookState::Stopped)
                {
                    hook.restarts += 1;
                    log::info!(
                        uid,
                        delay_seconds = restart_delay,
                        failures = hook.restarts;
                        "restarting hook"
                    );
                    state.start_hook(uid);
                }
                timer::TimeoutAction::Drop
            }) {
            Ok(token) => hook.restart = Some(token),
            Err(error) => log::error!(
                uid,
                error:% = error;
                "failed to schedule restart"
            ),
        }
    }
}

impl hyprwire::Dispatch<session_core_manager::SessionCoreManager> for SessiondHooks {
    fn event(
        &mut self,
        object: &session_core_manager::SessionCoreManager,
        event: <session_core_manager::SessionCoreManager as hyprwire::Object>::Event<'_>,
    ) {
        if let session_core_manager::Event::UserAdded { uid } = event
            && let Ok((uid_min, uid_max)) = uid_range()
        {
            log::info!(uid; "new user received");
            if !self.hooks.iter().any(|hook| hook.uid == uid)
                && uid >= uid_min
                && uid <= uid_max
                && let Some(user) = object.send_get_user::<Self>(uid)
            {
                self.hooks.push(Hook {
                    uid,
                    user,
                    enabled: false,
                    state: HookState::Stopped,
                    restarts: 0,
                    restart: None,
                });
            }
        }
    }
}

impl hyprwire::Dispatch<session_core_user::SessionCoreUser> for SessiondHooks {
    fn event(
        &mut self,
        object: &session_core_user::SessionCoreUser,
        event: <session_core_user::SessionCoreUser as hyprwire::Object>::Event<'_>,
    ) {
        let Some(hook) = self.hooks.iter_mut().find(|hook| &hook.user == object) else {
            return;
        };

        match event {
            session_core_user::Event::State { state } => {
                let uid = hook.uid;
                match state {
                    session_core_v1::UserState::Offline => {
                        hook.enabled = false;
                        self.stop_hook(uid);
                    }
                    session_core_v1::UserState::Online
                    | session_core_v1::UserState::Active
                    | session_core_v1::UserState::Lingering
                        if !hook.enabled =>
                    {
                        hook.enabled = true;
                        self.start_hook(uid);
                    }
                    _ => {}
                }
            }
            session_core_user::Event::Failed => {
                let uid = hook.uid;
                hook.enabled = false;
                self.stop_hook(uid);
            }
            _ => {}
        }
    }
}

impl hyprwire::Dispatch<session_management_session::SessionManagementSession> for SessiondHooks {
    fn event(
        &mut self,
        object: &session_management_session::SessionManagementSession,
        event: <session_management_session::SessionManagementSession as hyprwire::Object>::Event<
            '_,
        >,
    ) {
        if let session_management_session::Event::Env { env } = event {
            let Some(hook) = self.hooks.iter_mut().find(|hook| {
                matches!(
                    &hook.state,
                    HookState::WaitingForEnv {
                        object: hook_object,
                    } if object == hook_object
                )
            }) else {
                return;
            };

            let HookState::WaitingForEnv { object } = &hook.state else {
                return;
            };

            if let Some(cgroup_object) = object.send_delegate_cgroup::<Self>() {
                let envs = env
                    .iter()
                    .filter_map(|entry| {
                        let (name, value) = entry.split_once('=')?;
                        Some((name.to_owned(), value.to_owned()))
                    })
                    .collect();

                hook.state = HookState::WaitingForCgroup {
                    envs,
                    object: object.clone(),
                    cgroup_object,
                };
            }
        }
    }
}

impl hyprwire::Dispatch<session_management_cgroup::SessionManagementCgroup> for SessiondHooks {
    fn event(
        &mut self,
        object: &session_management_cgroup::SessionManagementCgroup,
        event: <session_management_cgroup::SessionManagementCgroup as hyprwire::Object>::Event<'_>,
    ) {
        if let session_management_cgroup::Event::Path { path } = event {
            let Some(hook) = self.hooks.iter_mut().find(|hook| {
                matches!(
                    &hook.state,
                    HookState::WaitingForCgroup {
                        object: _,
                        envs,
                        cgroup_object,
                    } if object == cgroup_object
                )
            }) else {
                return;
            };

            let HookState::WaitingForCgroup {
                envs,
                object,
                cgroup_object,
            } = &hook.state
            else {
                return;
            };

            let Some(user) = uzers::get_user_by_uid(hook.uid) else {
                log::error!(uid = hook.uid; "cannot start hook for unknown uid");
                return;
            };

            let procs = path::PathBuf::from(path).join("cgroup.procs");
            let uid = rustix::thread::Uid::from_raw(hook.uid);
            let gid = rustix::thread::Gid::from_raw(user.primary_group_id());
            let groups = user
                .groups()
                .unwrap_or_default()
                .into_iter()
                .map(|group| rustix::thread::Gid::from_raw(group.gid()))
                .collect::<Vec<_>>();

            let mut cmd = process::Command::new("/bin/sh");
            unsafe {
                cmd.pre_exec(move || {
                    let pid = process::id().to_string();

                    let mut file =
                        fs::OpenOptions::new()
                            .write(true)
                            .open(&procs)
                            .map_err(|error| {
                                io::Error::new(
                                    error.kind(),
                                    format!("failed to open {}: {error}", procs.display()),
                                )
                            })?;
                    file.write_all(pid.as_bytes()).map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!("failed to write {}: {error}", procs.display()),
                        )
                    })?;

                    rustix::thread::set_thread_groups(&groups)?;
                    rustix::thread::set_thread_gid(gid)?;
                    rustix::thread::set_thread_uid(uid)?;

                    Ok(())
                })
            };
            cmd.arg("-c")
                .arg(format!(
                    "
                    [ -r /etc/profile ] && . /etc/profile\n{}",
                    self.config.on_start
                ))
                .arg("sessiond-hook");

            for (key, value) in envs {
                cmd.env(key, value);
            }

            let notify_socket_path = self.state_path.join(uid.as_raw().to_string());
            cmd.env_remove("NOTIFY_SOCKET");

            let token = self.config.notify.and_then(|notify| match notify {
                config::Notify::Systemd => {
                    match sd_notify::notify_socket(&notify_socket_path, uid, gid) {
                        Ok(fd) => {
                            cmd.env("NOTIFY_SOCKET", &notify_socket_path);

                            let source = generic::Generic::new(
                                net::UnixDatagram::from(fd),
                                calloop::Interest {
                                    readable: true,
                                    writable: false,
                                },
                                calloop::Mode::Level,
                            );
                            match self.loop_handle.insert_source(source, {
                                let uid = hook.uid;
                                let path = notify_socket_path.clone();
                                move |_, socket, state| {
                                    let mut buf = [0u8; 4096];
                                    loop {
                                        let n = match socket.recv(&mut buf) {
                                            Ok(n) => n,
                                            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                                                return Ok(calloop::PostAction::Continue);
                                            }
                                            Err(err) => return Err(err),
                                        };
                                        if buf[..n]
                                            .split(|&b| b == b'\n')
                                            .any(|line| line == b"READY=1")
                                        {
                                            if let Some(hook) =
                                                state.hooks.iter_mut().find(|hook| hook.uid == uid)
                                                && let HookState::Running { token, object, .. } =
                                                    &mut hook.state
                                                && token.take().is_some()
                                            {
                                                object.send_commit();
                                            }
                                            let _ = fs::remove_file(&path);
                                            return Ok(calloop::PostAction::Remove);
                                        }
                                    }
                                }
                            }) {
                                Ok(token) => Some(token),
                                Err(err) => {
                                    log::error!(
                                        uid = hook.uid,
                                        error:% = err.error;
                                        "failed to register notify socket"
                                    );
                                    let _ = fs::remove_file(&notify_socket_path);
                                    None
                                }
                            }
                        }
                        Err(e) => {
                            log::warn!(
                                uid = hook.uid,
                                path:% = notify_socket_path.display(),
                                error:% = e;
                                "failed to create notify socket, treating hook as ready on spawn"
                            );
                            None
                        }
                    }
                }
            });

            let mut child = match cmd.spawn() {
                Ok(child) => {
                    if token.is_none() {
                        object.send_commit();
                    }
                    child
                }
                Err(e) => {
                    hook.state = HookState::Stopped;
                    log::error!(
                        exec:? = self.config.on_start,
                        uid = hook.uid,
                        error:% = e;
                        "failed to spawn hook"
                    );
                    if let Some(token) = token {
                        self.loop_handle.remove(token);
                        let _ = fs::remove_file(&notify_socket_path);
                    }
                    return;
                }
            };

            let Some(pid) = i32::try_from(child.id())
                .ok()
                .and_then(rustix::process::Pid::from_raw)
            else {
                log::error!(pid = child.id(); "cannot supervise hook with invalid pid");
                let _ = child.kill();
                let _ = child.wait();
                if let Some(token) = token {
                    self.loop_handle.remove(token);
                    let _ = fs::remove_file(&notify_socket_path);
                }
                return;
            };
            let pidfd = match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
            {
                Ok(pidfd) => pidfd,
                Err(err) => {
                    log::error!(
                       pid = child.id(),
                       error:% = err;
                       "cannot open pidfd for hook"
                    );
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(token) = token {
                        self.loop_handle.remove(token);
                        let _ = fs::remove_file(&notify_socket_path);
                    }
                    return;
                }
            };

            let fd_wrapper = unsafe { generic::FdWrapper::new(pidfd) };
            let source = generic::Generic::new(
                fd_wrapper,
                calloop::Interest {
                    readable: true,
                    writable: false,
                },
                calloop::Mode::Level,
            );

            let uid = hook.uid;
            if let Err(err) = self.loop_handle.insert_source(source, move |_, _, state| {
                let Some(hook) = state.hooks.iter_mut().find(|hook| hook.uid == uid) else {
                    return Ok(calloop::PostAction::Remove);
                };
                let (HookState::Running { child, .. } | HookState::Stopping { child }) =
                    &mut hook.state
                else {
                    return Ok(calloop::PostAction::Remove);
                };
                let Ok(Some(status)) = child.try_wait() else {
                    return Ok(calloop::PostAction::Reregister);
                };

                state.hook_exited(uid, status);
                Ok(calloop::PostAction::Remove)
            }) {
                log::error!(
                    uid = hook.uid,
                    error:% = err;
                    "failed to supervise hook"
                );
                let _ = child.kill();
                let _ = child.wait();
                if let Some(token) = token {
                    self.loop_handle.remove(token);
                    let _ = fs::remove_file(&notify_socket_path);
                }
                return;
            }

            hook.state = HookState::Running {
                token,
                object: object.clone(),
                _cgroup_object: cgroup_object.clone(),
                child,
            }
        }
    }
}

fn main() -> process::ExitCode {
    let cli = Cli::parse();
    if let Err(error) = init_logging(cli.log_target) {
        eprintln!("failed to initialize logging: {error:#}");
        return process::ExitCode::FAILURE;
    }

    let status = match run(cli) {
        Ok(()) => process::ExitCode::SUCCESS,
        Err(error) => {
            log::error!("application failed: {error:#}");
            process::ExitCode::FAILURE
        }
    };
    log::logger().flush();
    status
}

fn init_logging(log_target: LogTarget) -> anyhow::Result<()> {
    let log_level = match env::var("LOG_LEVEL") {
        Ok(log) if log == "trace" => log::LevelFilter::Trace,
        Ok(log) if log == "debug" => log::LevelFilter::Debug,
        Ok(log) if log == "warn" => log::LevelFilter::Warn,
        Ok(log) if log == "error" => log::LevelFilter::Error,
        Ok(log) if log == "off" => log::LevelFilter::Off,
        _ => log::LevelFilter::Info,
    };

    match log_target {
        LogTarget::Stderr => {
            env_logger::Builder::new()
                .filter(Some("sessiond_hooks"), log_level)
                .try_init()?;
        }
        LogTarget::Syslog => {
            logging::init_syslog(syslog::Facility::LOG_DAEMON, log_level, "sessiond-hooks")?;
        }
    }
    Ok(())
}

fn run(cli: Cli) -> anyhow::Result<()> {
    let config = config::Config::load(cli.config)?;

    let mut event_loop = calloop::EventLoop::try_new()?;

    let mut socket = client::Client::connect("/run/sessiond/sessiond.sock")?;
    let eq = socket.new_event_queue();

    let state_path = path::Path::new("/run/sessiond/hooks").join(process::id().to_string());
    fs::create_dir_all(&state_path)?;

    let mut sessiond_hooks = SessiondHooks {
        hooks: Vec::new(),
        loop_handle: event_loop.handle(),
        session_manager: None,
        config,
        state_path,
    };

    socket.add_implementation::<session_management_v2::SessionManagementV2>();
    socket.add_implementation::<session_core_v1::SessionCoreV1>();

    eq.wait_for_handshake(&mut sessiond_hooks)?;

    sessiond_hooks.session_manager =
        Some(socket.bind::<session_manager::SessionManager, _>(&eq, &mut sessiond_hooks, 1)?);
    log::info!("session manager connected");
    let _session_core_manager =
        socket.bind::<session_core_manager::SessionCoreManager, _>(&eq, &mut sessiond_hooks, 1)?;

    eq.roundtrip(&mut sessiond_hooks)?;

    let fd_wrapper =
        unsafe { generic::FdWrapper::new(socket.extract_loop_fd().try_clone_to_owned()?) };
    let source = generic::Generic::new(
        fd_wrapper,
        calloop::Interest {
            readable: true,
            writable: false,
        },
        calloop::Mode::Level,
    );
    event_loop
        .handle()
        .insert_source(source, move |_, _, state| {
            eq.dispatch_events(state, false).map_err(io::Error::other)?;

            Ok(calloop::PostAction::Continue)
        })?;

    event_loop.run(None, &mut sessiond_hooks, |_| {})?;

    Ok(())
}

hyprwire::delegate_noop!(SessiondHooks: session_manager::SessionManager);
