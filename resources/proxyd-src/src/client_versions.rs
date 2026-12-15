//! Versions advertised to providers. Cache both discoveries and fallbacks per process.
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

fn version(text: &str) -> Option<&str> {
    let text = text.trim();
    let value = text.strip_prefix('v').unwrap_or(text);
    let core = value.split(['-', '+']).next()?;
    (value.len() <= 80
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        && core.split('.').count() == 3
        && core
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())))
    .then_some(value)
}

fn cli_version(text: &str) -> Option<&str> {
    let mut words = text.trim().lines().next()?.split_whitespace();
    let first = words.next()?;
    version(match first {
        "grok" | "claude" | "claude-code" | "agy" => words.next()?,
        _ => first,
    })
}

// agy --version omits the changelist. Read its build stamp from that same
// executable in bounded chunks, retaining enough overlap for a split stamp.
fn changelist(file: impl Read) -> Option<String> {
    let mut reader = file.take(384 * 1024 * 1024);
    let mut buf = vec![0; 512 * 1024];
    let mut keep = 0;
    let marker = memchr::memmem::Finder::new(b"googlefile:/google_src/files/");
    loop {
        let n = reader.read(&mut buf[keep..]).ok()?;
        if n == 0 {
            return None;
        }
        let end = keep + n;
        for at in marker.find_iter(&buf[..end]) {
            let tail = &buf[at + marker.needle().len()..end];
            let len = tail.iter().take_while(|b| b.is_ascii_digit()).count();
            if (6..=16).contains(&len) && tail[len..].starts_with(b"/depot/google3") {
                return Some(String::from_utf8_lossy(&tail[..len]).into_owned());
            }
        }
        keep = end.min(64);
        buf.copy_within(end - keep..end, 0);
    }
}

fn package_version(path: &Path) -> Option<String> {
    let data: serde_json::Value =
        serde_json::from_reader(fs::File::open(path).ok()?.take(4 * 1024 * 1024)).ok()?;
    version(data["version"].as_str()?).map(str::to_owned)
}

fn app_resources(name: &str, linux: &str) -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        return dirs::home_dir()
            .map(|p| p.join("Applications"))
            .into_iter()
            .chain([PathBuf::from("/Applications")])
            .map(|p| p.join(format!("{name}.app/Contents/Resources")))
            .collect();
    }
    if cfg!(windows) {
        return dirs::data_local_dir()
            .map(|p| p.join("Programs"))
            .into_iter()
            .chain(std::env::var_os("ProgramFiles").map(PathBuf::from))
            .map(|p| p.join(name).join("resources"))
            .collect();
    }
    ["/usr/share", "/opt", "/usr/lib"]
        .into_iter()
        .map(|p| Path::new(p).join(linux).join("resources"))
        .collect()
}

fn app_version(resources: &Path) -> Option<String> {
    if let Some(v) = package_version(&resources.join("app/package.json")) {
        return Some(v);
    }
    // macOS Electron bundles can pack package.json inside app.asar.
    if cfg!(target_os = "macos") {
        let plist = fs::read_to_string(resources.parent()?.join("Info.plist")).ok()?;
        let raw = plist
            .split_once("<key>CFBundleShortVersionString</key>")?
            .1
            .trim_start()
            .strip_prefix("<string>")?
            .split_once("</string>")?
            .0;
        return version(raw).map(str::to_owned);
    }
    None
}

pub(crate) fn antigravity() -> &'static str {
    static VERSION: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        app_resources("Antigravity", "antigravity")
            .iter()
            .find_map(|p| app_version(p))
            .unwrap_or_else(|| "3.0.0".into())
    });
    &VERSION
}

const AGY_FALLBACK: (&str, &str) = ("1.5.30", "1042669935");
fn agy_pair(release: Option<String>, cl: Option<String>) -> (String, String) {
    // Never combine a different release's version with a pinned build number.
    release
        .zip(cl)
        .unwrap_or_else(|| (AGY_FALLBACK.0.into(), AGY_FALLBACK.1.into()))
}

pub(crate) async fn probe(name: &str) -> Option<(PathBuf, String)> {
    let path = crate::utils::find_command_path(name).or_else(|| {
        let path = dirs::home_dir()?.join(format!(
            ".{name}/bin/{name}{}",
            std::env::consts::EXE_SUFFIX
        ));
        crate::utils::is_executable_file(&path).then_some(path)
    })?;
    if !path.is_absolute() {
        return None;
    }
    let mut cmd = tokio::process::Command::new(&path);
    if let Some(search) = path.parent().and_then(crate::utils::prepend_path_entry) {
        cmd.env("PATH", search);
    }
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let out = tokio::time::timeout(
        Duration::from_secs(2),
        cmd.arg("--version").kill_on_drop(true).output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    Some((path, String::from_utf8(out.stdout).ok()?))
}

pub(crate) async fn cli(name: &str, fallback: &str) -> String {
    probe(name)
        .await
        .as_ref()
        .and_then(|(_, stdout)| cli_version(stdout))
        .unwrap_or(fallback)
        .to_owned()
}

pub(crate) async fn agy() -> &'static (String, String) {
    static AGY: tokio::sync::OnceCell<(String, String)> = tokio::sync::OnceCell::const_new();
    AGY.get_or_init(|| async {
        let Some((path, out)) = probe("agy").await else {
            return agy_pair(None, None);
        };
        let Some(release) = cli_version(&out) else {
            return agy_pair(None, None);
        };
        let build = tokio::task::spawn_blocking(move || changelist(fs::File::open(path).ok()?))
            .await
            .ok()
            .flatten();
        agy_pair(Some(release.to_owned()), build)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_versions_without_accepting_diagnostics_or_headers() {
        assert_eq!(cli_version("2.1.341 (Claude Code)\r\n"), Some("2.1.341"));
        assert_eq!(cli_version("grok 1.0.113 (abcdef)"), Some("1.0.113"));
        assert_eq!(cli_version("v1.5.31"), Some("1.5.31"));
        for invalid in ["", "error 1.2.3", "0.0.bad", "1.2.3/evil", "1.2"] {
            assert_eq!(cli_version(invalid), None);
        }
    }
    #[test]
    fn agy_uses_matching_release_and_build_or_the_complete_fallback() {
        let mut data = vec![0; 512 * 1024 - 8];
        data.extend_from_slice(b"googlefile:/google_src/files/1234567890/depot/google3");
        assert_eq!(
            agy_pair(Some("1.9.9".into()), changelist(data.as_slice())),
            ("1.9.9".into(), "1234567890".into())
        );
        assert_eq!(
            agy_pair(Some("1.9.9".into()), changelist(&b"bad"[..])),
            ("1.5.30".into(), "1042669935".into())
        );
    }
    #[test]
    fn reads_app_versions_from_the_installed_package() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("app");
        fs::create_dir(&app).unwrap();
        let package = app.join("package.json");
        fs::write(&package, r#"{"version":"5.8.13"}"#).unwrap();
        assert_eq!(app_version(temp.path()).as_deref(), Some("5.8.13"));
        fs::write(&package, r#"{"version":"bad"}"#).unwrap();
        assert_eq!(package_version(&package), None);
    }
}
