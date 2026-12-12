#![feature(rustc_private)]
#![warn(
    // warn on lints, that are included in `rust-lang/rust`s bootstrap
    rust_2018_idioms, unused_lifetimes,
    // and on rustc internal lints
    rustc::internal)]

// FIXME: switch to something more ergonomic here, once available.
// (Currently there is no way to opt into sysroot crates without `extern crate`.)
#[cfg(any(
    ohm_incremental_driver_hash,
    all(test, any(target_os = "linux", target_os = "macos"))
))]
extern crate rustc_data_structures;
extern crate rustc_driver;
extern crate rustc_interface;
extern crate rustc_session;
extern crate rustc_span;

mod argfile;
mod fix_argfiles;

// Override the C allocator in the same way that the `rustc` binary would do.
rustc_driver::override_c_allocator_in_binary!();

use clippy_utils::sym;
use declare_clippy_lint::LintListBuilder;
use rustc_interface::interface;
use rustc_session::config::ErrorOutputType;
use rustc_session::getopts::{Fail, Options};
use rustc_session::{EarlyDiagCtxt, Session};
use rustc_span::symbol::Symbol;

use std::env;
use std::io::Write as _;
use std::path::Path;
use std::process::ExitCode;

#[cfg(any(
    ohm_incremental_driver_hash,
    all(test, any(target_os = "linux", target_os = "macos"))
))]
mod incremental;

/// If a command-line option matches `find_arg`, then apply the predicate `pred` on its value. If
/// true, then return it. The parameter is assumed to be either `--arg=value` or `--arg value`.
fn arg_value(args: &[String], find_arg: &str, pred: impl Fn(&str) -> bool) -> bool {
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let mut arg = arg.splitn(2, '=');
        if arg.next() != Some(find_arg) {
            continue;
        }

        match arg.next().or_else(|| args.next()) {
            Some(v) if pred(v) => return true,
            _ => {},
        }
    }
    false
}

/// Returns true if this is `arg` or `arg=...`, otherwise returns false.
fn is_arg(argument: &str, key: &str) -> bool {
    argument
        .strip_prefix(key)
        .is_some_and(|s| s.is_empty() || s.starts_with('='))
}

#[test]
fn test_arg_value() {
    use std::ops::Not as _;

    let args = &["--bar=bar", "--foobar", "123", "--foo"].map(String::from);

    assert!(arg_value(&[], "--foobar", |_| true).not());
    assert!(arg_value(args, "--bar", |_| false).not());
    assert!(arg_value(args, "--bar", |_| true));
    assert!(arg_value(args, "--bar", |p| p == "bar"));
    assert!(arg_value(args, "--bar", |p| p == "foo").not());
    assert!(arg_value(args, "--foobar", |p| p == "foo").not());
    assert!(arg_value(args, "--foobar", |p| p == "123"));
    assert!(arg_value(args, "--foobar", |p| p.contains("12")));
    assert!(arg_value(args, "--foo", |_| true).not());
}

#[test]
fn test_has_arg() {
    assert!(is_arg("--foo=bar", "--foo"));
    assert!(is_arg("--baz", "--baz"));
    assert!(is_arg("-vV", "-vV"));

    assert!(
        ["--=bar", "--barr", "-bar", "bar"]
            .iter()
            .all(|arg| !is_arg(arg, "--bar"))
    );
}

/// Decode arguments sent by cargo-clippy, including the original separator-delimited format.
fn decode_clippy_args(encoded: &str) -> Vec<String> {
    if encoded.starts_with('[')
        && let Ok(args) = serde_json::from_str(encoded)
    {
        return args;
    }
    encoded
        .split("__CLIPPY_HACKERY__")
        .filter(|arg| !arg.is_empty())
        .map(str::to_owned)
        .collect()
}

fn take_flag(args: &mut Vec<String>, flag: &str) -> bool {
    let len = args.len();
    args.retain(|arg| arg != flag);
    args.len() != len
}

fn track_clippy_args(sess: &Session, args_env_var: Option<&str>) {
    sess.env_depinfo
        .borrow_mut()
        .insert((sym::CLIPPY_ARGS, args_env_var.map(Symbol::intern)));
}

/// Track files that may be accessed at runtime in `file_depinfo` so that cargo will re-run clippy
/// when any of them are modified
fn track_files(sess: &Session, #[cfg(ohm_driver_read_checksum)] driver: Option<&incremental::DriverInput>) {
    let mut file_depinfo = sess.file_depinfo.borrow_mut();

    // Used by `clippy::cargo` lints and to determine the MSRV. `cargo clippy` executes `clippy-driver`
    // with the current directory set to `CARGO_MANIFEST_DIR` so a relative path is fine
    if Path::new("Cargo.toml").exists() {
        file_depinfo.insert(sym::Cargo_toml);
    }

    // `clippy.toml` will be automatically tracked as it's loaded with `sess.source_map().load_file()`

    // A changed driver must rerun Clippy even when source and the reported version are unchanged.
    // This is required for incremental lint queries in release builds as well as development.
    #[cfg(ohm_driver_read_checksum)]
    if let Some(read) = driver.and_then(|driver| driver.observed.as_ref()) {
        file_depinfo.record_read(Symbol::intern(&read.path), read.len, read.checksum);
        return;
    }
    if let Ok(current_exe) = env::current_exe()
        && let Some(current_exe) = current_exe.to_str()
    {
        file_depinfo.insert(Symbol::intern(current_exe));
    }
}

struct DefaultCallbacks;
impl rustc_driver::Callbacks for DefaultCallbacks {}

/// This is different from `DefaultCallbacks` that it will inform Cargo to track the value of
/// `CLIPPY_ARGS` environment variable.
struct RustcCallbacks {
    clippy_args_var: Option<String>,
}

impl rustc_driver::Callbacks for RustcCallbacks {
    fn config(&mut self, config: &mut interface::Config) {
        let clippy_args_var = self.clippy_args_var.take();
        config.track_state = Some(Box::new(move |sess| {
            track_clippy_args(sess, clippy_args_var.as_deref());
        }));
        config.extra_symbols = sym::EXTRA_SYMBOLS.into();
    }
}

struct ClippyCallbacks {
    clippy_args_var: Option<String>,
    argfile_fingerprint: Option<String>,
    ordered_lints: bool,
}

impl rustc_driver::Callbacks for ClippyCallbacks {
    #[expect(rustc::bad_opt_access, reason = "necessary in clippy driver to set `mir_opt_level`")]
    fn config(&mut self, config: &mut interface::Config) {
        #[cfg(ohm_source_file_hash)]
        clippy_utils::source::SOURCE_FILE_INPUT.get_or_init(|| {
            |tcx, id| {
                let _ = tcx.source_file_hash(id);
            }
        });
        let argfile_fingerprint = self.argfile_fingerprint.take();
        let previous = config.register_lints.take();
        let clippy_args_var = self.clippy_args_var.take();
        #[cfg(ohm_incremental_driver_hash)]
        let conf_snapshot = clippy_config::snapshot_conf_file();
        #[cfg(ohm_incremental_driver_hash)]
        let driver_input = incremental::configure(config, &conf_snapshot, clippy_args_var.as_deref());
        #[cfg(ohm_incremental_driver_hash)]
        let incremental_lints = driver_input.is_some();
        #[cfg(not(ohm_incremental_driver_hash))]
        let incremental_lints = false;
        config.track_state = Some(Box::new(move |sess| {
            track_clippy_args(sess, clippy_args_var.as_deref());
            if let Some(fingerprint) = &argfile_fingerprint {
                sess.env_depinfo
                    .borrow_mut()
                    .insert((Symbol::intern(argfile::ENV), Some(Symbol::intern(fingerprint))));
            }
            track_files(
                sess,
                #[cfg(ohm_driver_read_checksum)]
                driver_input.as_ref(),
            );

            sess.env_depinfo.borrow_mut().insert((
                sym::CLIPPY_DISABLE_DOCS_LINKS,
                env::var("CLIPPY_DISABLE_DOCS_LINKS")
                    .ok()
                    .map(|value| Symbol::intern(&value)),
            ));

            // Trigger a rebuild if CLIPPY_CONF_DIR changes. The value must be a valid string so
            // changes between dirs that are invalid UTF-8 will not trigger rebuilds
            sess.env_depinfo.borrow_mut().insert((
                sym::CLIPPY_CONF_DIR,
                env::var("CLIPPY_CONF_DIR").ok().map(|dir| Symbol::intern(&dir)),
            ));
        }));
        // Retain the verified configuration and driver inputs even when all late passes
        // need to run together to preserve the order of overlapping suggestions.
        let module_lints = incremental_lints && !self.ordered_lints;
        config.register_lints = Some(Box::new(move |sess, lint_store| {
            // technically we're ~guaranteed that this is none but might as well call anything that
            // is there already. Certainly it can't hurt.
            if let Some(previous) = &previous {
                (previous)(sess, lint_store);
            }

            let mut list_builder = LintListBuilder::default();
            list_builder.insert(clippy_lints::declared_lints::LINTS);
            list_builder.register(lint_store);

            #[cfg(ohm_incremental_driver_hash)]
            let conf = if incremental_lints {
                clippy_config::Conf::load_snapshot(sess, &conf_snapshot)
            } else {
                clippy_config::Conf::load(sess)
            };
            #[cfg(not(ohm_incremental_driver_hash))]
            let conf = clippy_config::Conf::load(sess);
            clippy_lints::register_lint_passes(lint_store, conf, module_lints);

            #[cfg(feature = "internal")]
            clippy_lints_internal::register_lints(lint_store);
        }));
        config.extra_symbols = sym::EXTRA_SYMBOLS.into();

        // FIXME: #4825; This is required, because Clippy lints that are based on MIR have to be
        // run on the unoptimized MIR. On the other hand this results in some false negatives. If
        // MIR passes can be enabled / disabled separately, we should figure out, what passes to
        // use for Clippy.
        config.opts.unstable_opts.mir_opt_level = Some(0);
        config.opts.unstable_opts.mir_enable_passes =
            vec![("CheckNull".to_owned(), false), ("CheckAlignment".to_owned(), false)];

        // Disable flattening and inlining of format_args!(), so the HIR matches with the AST.
        config.opts.unstable_opts.flatten_format_args = false;
    }
}

fn display_help() -> ExitCode {
    if writeln!(&mut anstream::stdout().lock(), "{}", help_message()).is_err() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

const BUG_REPORT_URL: &str = "https://github.com/rust-lang/rust-clippy/issues/new?template=ice.yml";

enum DriverCommand {
    Rustc(usize),
    Version,
    Help,
}

/// Finds driver options without consuming rustc option values or reading argument files.
fn driver_command(args: &[String]) -> Option<DriverCommand> {
    // An argument file can supply an option that consumes the next token, or `--`.
    let args = args.split(|arg| arg.starts_with('@')).next().unwrap_or_default();
    let end = args
        .iter()
        .rposition(|arg| matches!(arg.as_str(), "--rustc" | "--version" | "-V" | "--help" | "-h"))?;
    let options = compiler_options();

    let mut command = None;
    let mut args = args[..=end].iter().enumerate();
    while let Some((pos, arg)) = args.next() {
        match arg.as_str() {
            "--" => break,
            "--rustc" => return Some(DriverCommand::Rustc(pos)),
            "--version" | "-V" => command = Some(DriverCommand::Version),
            "--help" | "-h" if command.is_none() => command = Some(DriverCommand::Help),
            arg if arg.starts_with('-') && matches!(options.parse([arg]), Err(Fail::ArgumentMissing(_))) => {
                args.next();
            },
            _ => {},
        }
    }
    command
}

/// Build the same option table rustc uses to distinguish flags from their operands.
fn compiler_options() -> Options {
    let mut options = Options::new();
    for option in rustc_session::config::rustc_optgroups() {
        option.apply(&mut options);
    }
    options
}

/// Recognize an explicit sysroot without mistaking an option value or input for the flag.
fn has_sysroot(args: &[String]) -> bool {
    args.iter().any(|arg| is_arg(arg, "--sysroot"))
        && compiler_options()
            .parse(args)
            .is_ok_and(|matches| matches.opt_present("sysroot"))
}

/// Apply the fallback sysroot after resolving compiler arguments, including streams.
fn run_compiler(
    early_dcx: &EarlyDiagCtxt,
    args: &mut Vec<String>,
    callbacks: &mut (dyn rustc_driver::Callbacks + Send),
) -> ExitCode {
    let mut copies = Vec::new();
    let mut handles = Vec::new();
    if let Ok(sysroot) = env::var("SYSROOT") {
        let explicit = if args[1..].iter().any(|arg| arg.starts_with('@')) {
            if let Err(error) = fix_argfiles::snapshot(args, &mut handles, &mut copies) {
                eprintln!("error: failed to load argument file: {error}");
                return ExitCode::FAILURE;
            }
            has_sysroot(&rustc_driver::args::arg_expand_all(early_dcx, &args[1..]))
        } else {
            has_sysroot(&args[1..])
        };
        if !explicit {
            args.splice(1..1, ["--sysroot".into(), sysroot]);
        }
    }
    rustc_driver::run_compiler(args, callbacks);
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let early_dcx = EarlyDiagCtxt::new(ErrorOutputType::default());

    rustc_driver::init_rustc_env_logger(&early_dcx);

    rustc_driver::install_ice_hook(BUG_REPORT_URL, |dcx| {
        // FIXME: this macro calls unwrap internally but is called in a panicking context!  It's not
        // as simple as moving the call from the hook to main, because `install_ice_hook` doesn't
        // accept a generic closure.
        let version_info = rustc_tools_util::get_version_info!();
        dcx.note(format!("Clippy version: {version_info}"));
    });

    rustc_driver::catch_with_exit_code(move || {
        let mut orig_args = rustc_driver::args::raw_args(&early_dcx);

        // make "clippy-driver --rustc" work like a subcommand that passes further args to "rustc"
        // for example `clippy-driver --rustc --version` will print the rustc version that clippy-driver
        // uses
        let command = driver_command(&orig_args[1..]);
        if let Some(DriverCommand::Rustc(pos)) = command {
            orig_args.remove(pos + 1);
            orig_args[0] = "rustc".to_string();

            return run_compiler(&early_dcx, &mut orig_args, &mut DefaultCallbacks);
        }

        if matches!(command, Some(DriverCommand::Version)) {
            let version_info = rustc_tools_util::get_version_info!();

            return match writeln!(&mut anstream::stdout().lock(), "{version_info}") {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            };
        }

        // Setting RUSTC_WRAPPER causes Cargo to pass 'rustc' as the first argument.
        // We're invoking the compiler programmatically, so we ignore this/
        let wrapper_mode = orig_args.get(1).map(Path::new).and_then(Path::file_stem) == Some("rustc".as_ref());

        if wrapper_mode {
            // we still want to be able to invoke it normally though
            orig_args.remove(1);
        }

        if !wrapper_mode && (matches!(command, Some(DriverCommand::Help)) || orig_args.len() == 1) {
            return display_help();
        }

        let mut args: Vec<String> = orig_args.clone();

        let clippy_args_var = env::var("CLIPPY_ARGS").ok();
        let mut clippy_args = decode_clippy_args(clippy_args_var.as_deref().unwrap_or_default());
        let ordered_lints = take_flag(&mut clippy_args, "--ohm-ordered-lints");
        let no_deps = take_flag(&mut clippy_args, "--no-deps");

        // If no Clippy lints will be run we do not need to run Clippy
        let cap_lints_allow = arg_value(&orig_args, "--cap-lints", |val| val == "allow")
            && !arg_value(&orig_args, "--force-warn", |val| val.contains("clippy::"));

        // If `--no-deps` is enabled only lint the primary package
        let relevant_package = !no_deps || env::var("CARGO_PRIMARY_PACKAGE").is_ok();

        // Do not run Clippy for Cargo's info queries so that invalid CLIPPY_ARGS are not cached
        // https://github.com/rust-lang/cargo/issues/14385
        let info_query = args.iter().any(|arg| arg == "-vV")
            || arg_value(&orig_args, "--print", |val| val != "crate-root-lint-levels");

        let clippy_enabled = !cap_lints_allow && relevant_package && !info_query;
        if clippy_enabled {
            let argfiles: Vec<_> = clippy_args.iter().filter_map(|arg| arg.strip_prefix('@')).collect();
            // A dependency may create or replace a response file after the frontend starts.
            // Record the compiler's inputs. A stream can only be consumed by rustc itself.
            let argfile_fingerprint = (!argfiles.is_empty()).then(|| {
                env::current_dir()
                    .ok()
                    .and_then(|root| argfile::fingerprint(&root, &argfiles))
                    .unwrap_or_else(|| "volatile".into())
            });
            args.splice(1..1, ["--cfg".into(), "clippy".into()]);
            args.extend(clippy_args);
            let mut replay_handles = Vec::new();
            if let Some(dir) = env::var_os(argfile::FIX_DIR)
                && let Err(error) = fix_argfiles::prepare(Path::new(&dir), &mut args, &mut replay_handles)
            {
                eprintln!("error: could not replay Clippy argument file: {error}");
                return ExitCode::FAILURE;
            }
            run_compiler(
                &early_dcx,
                &mut args,
                &mut ClippyCallbacks {
                    clippy_args_var,
                    argfile_fingerprint,
                    ordered_lints,
                },
            )
        } else {
            run_compiler(&early_dcx, &mut args, &mut RustcCallbacks { clippy_args_var })
        }
    })
}

#[must_use]
fn help_message() -> &'static str {
    color_print::cstr!(
        "Checks a file to catch common mistakes and improve your Rust code.
Run <cyan>clippy-driver</> with the same arguments you use for <cyan>rustc</>

<green,bold>Usage</>:
    <cyan,bold>clippy-driver</> <cyan>[OPTIONS] INPUT</>

<green,bold>Common options:</>
    <cyan,bold>-h</>, <cyan,bold>--help</>               Print this message
    <cyan,bold>-V</>, <cyan,bold>--version</>            Print version info and exit
    <cyan,bold>--rustc</>                  Pass all arguments to <cyan>rustc</>

<green,bold>Allowing / Denying lints</>
You can use tool lints to allow or deny lints from your code, e.g.:

    <yellow,bold>#[allow(clippy::needless_lifetimes)]</>
"
    )
}
