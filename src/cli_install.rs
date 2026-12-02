//! `verve install`: install `package.json` dependencies without Node or npm, using [`crate::npm`].

#[cfg(feature = "npm")]
use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(feature = "npm")]
const USAGE: &str = "usage: verve install [flags] [dir]

flags: --omit=dev|--production, --omit=optional|--no-optional, --offline,
       --no-package-lock|--no-lockfile, --registry=<url>, --cache=<dir>,
       --no-cache, --use-env-proxy, -h/--help";

#[cfg(feature = "npm")]
struct InstallArgs {
    dir: PathBuf,
    options: crate::npm::InstallOptions,
}

#[cfg(feature = "npm")]
enum Action {
    Run(Box<InstallArgs>),
    Help,
}

#[cfg(feature = "npm")]
fn default_cache_dir() -> Option<PathBuf> {
    crate::code_cache::default_dir()
        .and_then(|dir| dir.parent().map(|parent| parent.join("npm-cache")))
}

#[cfg(feature = "npm")]
fn env_proxy() -> Option<String> {
    for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Ok(val) = std::env::var(name)
            && !val.trim().is_empty()
        {
            return Some(val);
        }
    }
    None
}

#[cfg(feature = "npm")]
fn parse(args: Vec<String>) -> Result<Action, String> {
    let mut options = crate::npm::InstallOptions {
        include_dev: true,
        cache_dir: default_cache_dir(),
        ..crate::npm::InstallOptions::default()
    };
    if let Ok(reg) = std::env::var("NPM_CONFIG_REGISTRY")
        && !reg.trim().is_empty()
    {
        options.registry = crate::npm::Url::parse(reg.trim())
            .map_err(|e| format!("invalid NPM_CONFIG_REGISTRY: {e}"))?;
    }
    if std::env::var("NODE_USE_ENV_PROXY").is_ok_and(|v| v == "1") {
        options.proxy = env_proxy();
    }
    let mut dir = PathBuf::from(".");
    let mut dir_set = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let (flag, val) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v.to_owned())),
            None => (arg.as_str(), None),
        };
        let mut next_val = |name: &str| -> Result<String, String> {
            match &val {
                Some(v) => Ok(v.clone()),
                None => iter.next().ok_or_else(|| format!("{name} needs a value")),
            }
        };
        match flag {
            "-h" | "--help" => return Ok(Action::Help),
            "--production" | "--prod" => options.include_dev = false,
            "--dev" => options.include_dev = true,
            "--no-optional" => options.include_optional = false,
            "--offline" => options.offline = true,
            "--no-package-lock" | "--no-lockfile" => {
                options.use_lockfile = false;
                options.write_lockfile = false;
            }
            "--no-cache" => options.cache_dir = None,
            "--use-env-proxy" => options.proxy = env_proxy(),
            "--omit" => match next_val("--omit")?.as_str() {
                "dev" => options.include_dev = false,
                "optional" => options.include_optional = false,
                other => return Err(format!("unknown --omit target: {other}")),
            },
            "--include" => match next_val("--include")?.as_str() {
                "dev" => options.include_dev = true,
                "optional" => options.include_optional = true,
                other => return Err(format!("unknown --include target: {other}")),
            },
            "--registry" => {
                let raw = next_val("--registry")?;
                options.registry = crate::npm::Url::parse(&raw)
                    .map_err(|e| format!("invalid --registry {raw}: {e}"))?;
            }
            "--cache" => options.cache_dir = Some(PathBuf::from(next_val("--cache")?)),
            other if other.starts_with('-') => return Err(format!("unknown flag {other}")),
            other => {
                if dir_set {
                    return Err(format!("unexpected argument {other}"));
                }
                dir = PathBuf::from(other);
                dir_set = true;
            }
        }
    }
    Ok(Action::Run(Box::new(InstallArgs { dir, options })))
}

#[cfg(feature = "npm")]
fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Runs `verve install` with the arguments after `install`.
#[cfg(feature = "npm")]
pub(crate) fn run(args: Vec<String>) -> ExitCode {
    let parsed = match parse(args) {
        Ok(Action::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Action::Run(parsed)) => parsed,
        Err(message) => {
            eprintln!("verve install: {message}\n{USAGE}");
            return ExitCode::from(9);
        }
    };
    let started = std::time::Instant::now();
    match crate::npm::install(&parsed.dir, &parsed.options) {
        Ok(report) => {
            let elapsed = started.elapsed().as_secs_f64();
            let source = if report.from_lockfile {
                " (from package-lock.json)"
            } else {
                ""
            };
            println!(
                "verve install: {} installed, {} unchanged, {} removed, {} skipped{} in {:.2}s ({} downloaded)",
                report.installed.len(),
                report.unchanged.len(),
                report.removed.len(),
                report.skipped.len(),
                source,
                elapsed,
                format_bytes(report.downloaded_bytes),
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("verve install: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(feature = "npm"))]
pub(crate) fn run(_args: Vec<String>) -> ExitCode {
    eprintln!("verve install: this binary was built without the `npm` feature");
    ExitCode::FAILURE
}

#[cfg(all(test, feature = "npm"))]
mod tests {
    use super::*;

    #[test]
    fn parses_install_flags_and_directory() {
        let Action::Run(args) = parse(vec![
            "--omit=dev".into(),
            "--no-optional".into(),
            "--offline".into(),
            "--no-lockfile".into(),
            "--no-cache".into(),
            "--registry=https://registry.example.test/".into(),
            "./my-app".into(),
        ])
        .expect("parse") else {
            panic!("expected Run");
        };
        assert_eq!(args.dir, PathBuf::from("./my-app"));
        assert!(!args.options.include_dev);
        assert!(!args.options.include_optional);
        assert!(args.options.offline);
        assert!(!args.options.use_lockfile);
        assert!(!args.options.write_lockfile);
        assert!(args.options.cache_dir.is_none());
        assert_eq!(
            args.options.registry.as_str(),
            "https://registry.example.test/"
        );
    }

    #[test]
    fn rejects_unknown_install_flags() {
        assert!(parse(vec!["--bogus".into()]).is_err());
        assert!(parse(vec!["--omit=bogus".into()]).is_err());
    }
}
