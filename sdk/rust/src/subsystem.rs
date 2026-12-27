//! The subsystem that an author writes, and the program that runs it.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use crate::config::{default_user_data, Config};
use crate::context::Context;
use crate::control::ControlConfig;
use crate::error::{Error, Result};
use crate::lifecycle::{DeviceState, Hook};
use crate::logger::{LogLevel, Logger};
use crate::package::Package;
use crate::role::Role;
use crate::runtime::{Runtime, Setup};

/// One subsystem of a robot. R2Kernel calls these methods one after the other;
/// handlers and threads of the subsystem run at the same time as them, so
/// changing values belong behind a `Mutex` or an atomic.
///
/// An error stops the step that called the method. After an error of
/// `on_initialize` or `on_start` the subsystem stays visible with the state
/// `Error`.
pub trait Subsystem: Send + Sync + 'static {
    /// One of [`role::App`](crate::role::App), [`role::Component`](crate::role::Component),
    /// [`role::Gateway`](crate::role::Gateway) and [`role::Compound`](crate::role::Compound),
    /// as the manifest says.
    type Role: Role;

    /// Registers the endpoints. Nothing moves yet.
    fn on_initialize(&self, ctx: &Context<Self::Role>) -> Result<()>;
    /// Starts the work. Requests are answered after it returned.
    fn on_start(&self, ctx: &Context<Self::Role>) -> Result<()>;
    /// Ends the work and frees the device. New requests are already refused, and
    /// running handlers had one second to end; one that waits longer still runs.
    fn on_terminate(&self, ctx: &Context<Self::Role>) -> Result<()>;
    /// Brings the subsystem back after a fault. It continues as `Ready`.
    fn on_reset(&self, ctx: &Context<Self::Role>) -> Result<()>;

    /// Holds the outputs safe and keeps the subsystem alive. Refused unless the subsystem
    /// implements it.
    fn on_pause(&self, _ctx: &Context<Self::Role>) -> Result<()> {
        Err(unsupported("pause"))
    }
    /// Continues after a pause. Refused unless the subsystem implements it.
    fn on_resume(&self, _ctx: &Context<Self::Role>) -> Result<()> {
        Err(unsupported("resume"))
    }
    /// Ends the work so that it can start again. Refused unless the subsystem implements it.
    fn on_stop(&self, _ctx: &Context<Self::Role>) -> Result<()> {
        Err(unsupported("stop"))
    }
    /// The subsystem or an operator reported a fault.
    fn on_fault(&self, _ctx: &Context<Self::Role>, _reason: Option<&str>) -> Result<()> {
        Ok(())
    }
    /// The subsystem or an operator reported limited abilities.
    fn on_degraded(&self, _ctx: &Context<Self::Role>, _reason: Option<&str>) -> Result<()> {
        Ok(())
    }
    /// Called after every change of the state.
    fn on_state_changed(&self, _ctx: &Context<Self::Role>, _state: DeviceState) {}
}

fn unsupported(transition: &str) -> Error {
    Error::refused("not_supported", format!("this subsystem does not support {transition}"))
}

/// Name and files of a subsystem.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// The name in the manifest, such as `gateway.imu`.
    pub name: String,
    /// The least severe records to keep.
    pub log_level: LogLevel,
    /// Folder of the log and the settings. Without it, `userdata` in
    /// `R2KERNEL_PACKAGE_RUNTIME_DIR`, which Control sets for a package, or
    /// `./userdata`. Settings that a package brings in `./userdata/config` are
    /// then read until the program saves its own.
    pub user_data_path: Option<PathBuf>,
    /// The manifest; without it the usual places are searched.
    pub manifest_path: Option<PathBuf>,
    /// The deployment; without it the usual places are searched.
    pub deployment_manifest_path: Option<PathBuf>,
    /// Requirement to `subsystem.interface`. Those in `R2KERNEL_BINDINGS`,
    /// from the launcher, replace them.
    pub launch_bindings: BTreeMap<String, String>,
    /// Dictionary folders to use instead of the installed ones.
    pub schema_roots: Option<Vec<PathBuf>>,
}

impl Options {
    /// The defaults for a subsystem with this name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            log_level: LogLevel::default(),
            user_data_path: None,
            manifest_path: None,
            deployment_manifest_path: None,
            launch_bindings: BTreeMap::new(),
            schema_roots: None,
        }
    }

    /// Reads `--name`, `--user-data-path`, `--log-level`, `--manifest`,
    /// `--deployment` and `--bind REQUIREMENT=SUBSYSTEM.INTERFACE` from the
    /// command line. Any other argument is an error.
    pub fn from_args(default_name: &str) -> Result<Self> {
        Self::parse(default_name, std::env::args().skip(1))
    }

    fn parse(default_name: &str, arguments: impl IntoIterator<Item = String>) -> Result<Self> {
        let mut options = Self::new(default_name);
        let mut arguments = arguments.into_iter();
        while let Some(argument) = arguments.next() {
            let (flag, inline) = match argument.split_once('=') {
                Some((flag, value)) if flag.starts_with("--") => (flag.to_string(), Some(value.to_string())),
                _ => (argument, None),
            };
            let mut value = || inline.clone().or_else(|| arguments.next())
                .ok_or_else(|| Error::Config(format!("{flag} needs a value")));
            // The Python programs write these words with underscores.
            match flag.replace('_', "-").as_str() {
                "--name" => options.name = value()?,
                "--user-data-path" => options.user_data_path = Some(value()?.into()),
                "--log-level" => options.log_level = LogLevel::parse(&value()?),
                "--manifest" | "--manifest-path" => options.manifest_path = Some(value()?.into()),
                "--deployment" | "--deployment-manifest-path" => options.deployment_manifest_path = Some(value()?.into()),
                "--bind" => {
                    let binding = value()?;
                    let (requirement, provider) = binding.split_once('=')
                        .ok_or_else(|| Error::Config(format!("--bind needs REQUIREMENT=SUBSYSTEM.INTERFACE, not {binding}")))?;
                    options.launch_bindings.insert(requirement.into(), provider.into());
                }
                _ => return Err(Error::Config(format!("unknown argument {flag}"))),
            }
        }
        Ok(options)
    }
}

/// A subsystem in this process. Dropping it ends the subsystem.
///
/// [`run`] is enough for a program with one subsystem. This type is for
/// programs that hold several, and for tests.
pub struct Running<S: Subsystem> {
    subsystem: Arc<S>,
    context: Context<S::Role>,
}

impl<S: Subsystem> Running<S> {
    /// Reads the manifest and the settings. Nothing is sent yet.
    pub fn new(options: Options, subsystem: S) -> Result<Self> {
        Self::with_control(options, ControlConfig::from_env(), subsystem)
    }

    pub(crate) fn with_control(options: Options, control: ControlConfig, subsystem: S) -> Result<Self> {
        crate::library::ensure_available()?;
        crate::locked_memory::limit()?;
        let absolute = |path: PathBuf| {
            std::path::absolute(&path).map_err(|error| Error::Config(format!("{}: {error}", path.display())))
        };
        let (folder, packaged_config) = options.user_data_path.clone().map_or_else(default_user_data, |folder| (folder, None));
        let folder = absolute(folder)?;
        let log = Arc::new(Logger::new(&options.name, options.log_level, &folder.join("log")));
        let config = Config::load(folder.join("config"), packaged_config.map(absolute).transpose()?)?;
        let package = Package::load(&options, &folder, S::Role::NAME, &log)?;
        let runtime = Runtime::new(Setup {
            package, control, log, config, user_data_path: folder, schema_roots: options.schema_roots,
        });
        let context = Context::<S::Role>::new(Arc::clone(&runtime));
        let subsystem = Arc::new(subsystem);
        let (author, weak) = (Arc::clone(&subsystem), Arc::downgrade(&runtime));
        runtime.set_hooks(Box::new(move |hook| {
            // The runtime runs this hook, so it exists.
            let Some(runtime) = weak.upgrade() else { return Ok(()) };
            let ctx = &Context::new(runtime);
            match hook {
                Hook::Initialize => author.on_initialize(ctx),
                Hook::Start => author.on_start(ctx),
                Hook::Pause => author.on_pause(ctx),
                Hook::Resume => author.on_resume(ctx),
                Hook::Stop => author.on_stop(ctx),
                Hook::Reset => author.on_reset(ctx),
                Hook::Fault(reason) => author.on_fault(ctx, reason),
                Hook::Degraded(reason) => author.on_degraded(ctx, reason),
                Hook::Terminate => author.on_terminate(ctx),
                Hook::StateChanged(state) => {
                    author.on_state_changed(ctx, state);
                    Ok(())
                }
            }
        }));
        Ok(Self { subsystem, context })
    }

    /// The value that the author gave to [`new`](Self::new).
    pub fn subsystem(&self) -> &S {
        &self.subsystem
    }

    /// The context that the methods of the subsystem receive.
    pub fn context(&self) -> &Context<S::Role> {
        &self.context
    }

    /// Registers with R2Kernel and checks the endpoints against the manifest.
    pub fn initialize(&self) -> Result<()> {
        self.context.runtime.initialize()
    }

    /// Starts the work and answers requests.
    pub fn start(&self) -> Result<()> {
        self.context.runtime.start()
    }

    /// Ends the subsystem. It cannot be started again.
    pub fn terminate(&self) -> Result<()> {
        self.context.runtime.terminate()
    }
}

impl<S: Subsystem> Drop for Running<S> {
    fn drop(&mut self) {
        // Its failure was logged; nobody is left to receive it. A handler that
        // drops its own subsystem is refused, and the runtime ends with the process.
        let _ = self.terminate();
    }
}

/// Runs `subsystem` until the process is asked to end (SIGINT or SIGTERM) or
/// [`Context::request_shutdown`] is called.
///
/// A subsystem whose initialization or start fails stays visible to the
/// operator with the state `Error`; a failure before that ends the program
/// with exit code 1.
pub fn run<S: Subsystem>(options: Result<Options>, subsystem: S) -> ExitCode {
    signals::watch();
    let running = match options.and_then(|options| Running::new(options, subsystem)) {
        Ok(running) => running,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = &running.context.runtime;
    let started = running.initialize().and_then(|()| running.start());
    if started.is_err() && !runtime.has_session() {
        // Control never learned about this subsystem; its log has the reason.
        return ExitCode::FAILURE;
    }
    while !signals::is_requested() && !runtime.is_shutdown_requested() {
        runtime.wait_for_shutdown(Duration::from_millis(100));
    }
    if running.terminate().is_ok() && started.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// Whether SIGINT or SIGTERM arrived in a program of [`run`].
pub(crate) fn is_end_requested() -> bool {
    signals::is_requested()
}

/// SIGINT and SIGTERM as a flag.
mod signals {
    use std::sync::atomic::{AtomicBool, Ordering};

    static REQUESTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn request(signal: libc::c_int) {
        REQUESTED.store(true, Ordering::Release);
        // The second signal ends a program whose subsystem does not.
        // SAFETY: `signal` is async-signal-safe.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }

    pub fn watch() {
        for signal in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: the handler only stores to an atomic and calls `signal`.
            unsafe { libc::signal(signal, request as extern "C" fn(libc::c_int) as libc::sighandler_t) };
        }
    }

    pub fn is_requested() -> bool {
        REQUESTED.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_names_the_files() {
        let parse = |arguments: &[&str]| Options::parse("gateway.imu", arguments.iter().map(|text| text.to_string()));
        assert_eq!(parse(&[]).unwrap(), Options::new("gateway.imu"));
        let options = parse(&["--name", "gateway.imu_2", "--user_data_path=/tmp/x", "--log-level", "warning",
            "--manifest", "a.yaml", "--deployment", "b.yaml", "--bind", "imu=gateway.imu.samples"]).unwrap();
        assert_eq!(options.name, "gateway.imu_2");
        assert_eq!(options.user_data_path, Some(PathBuf::from("/tmp/x")));
        assert_eq!(options.log_level, LogLevel::Warn);
        assert_eq!(options.manifest_path, Some("a.yaml".into()));
        assert_eq!(options.deployment_manifest_path, Some("b.yaml".into()));
        assert_eq!(options.launch_bindings["imu"], "gateway.imu.samples");
        assert_eq!(parse(&["--speed", "3"]).unwrap_err(), Error::Config("unknown argument --speed".into()));
        assert_eq!(parse(&["--name"]).unwrap_err(), Error::Config("--name needs a value".into()));
    }
}
