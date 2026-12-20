//! Where a core lives (socket, holder socket, state, config) and how its
//! state files are read and written.

use crate::rpc::RpcError;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Where one core keeps its socket and state. `HC_SESSION` names an isolated core.
pub struct Paths {
    pub socket: PathBuf,
    pub holder_socket: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
}

fn xdg(var: &str, fallback: PathBuf) -> PathBuf {
    std::env::var_os(var).filter(|v| !v.is_empty()).map_or(fallback, PathBuf::from)
}

/// The system config MacPorts installs for a headless core: `${prefix}/etc/<port>/`
/// (ADR-0002), under the project name `herdr` rather than the binary name
/// `herdr-core`. A user config wins when it exists. `/opt/local` is the standard
/// MacPorts prefix; an installation with another prefix needs this path changed.
pub(crate) const MACPORTS_CONFIG: &str = "/opt/local/etc/herdr/config.toml";

pub(crate) fn config_path(config_home: PathBuf) -> PathBuf {
    #[cfg(target_os = "macos")]
    let macports: Option<&Path> = Some(Path::new(MACPORTS_CONFIG));
    #[cfg(not(target_os = "macos"))]
    let macports: Option<&Path> = None;
    config_path_with(xdg("XDG_CONFIG_HOME", config_home), macports)
}

fn config_path_with(config_home: PathBuf, macports: Option<&Path>) -> PathBuf {
    let xdg_config = config_home.join("herdr-core").join("config.toml");
    if xdg_config.is_file() {
        return xdg_config;
    }
    if let Some(macports) = macports
        && macports.is_file()
    {
        return macports.to_path_buf();
    }
    xdg_config
}

/// Where user templates live: beside the user config, even when the config file
/// being read is the MacPorts system fallback.
fn config_dir_with(config: &Path, config_home: impl FnOnce() -> PathBuf) -> PathBuf {
    if config == Path::new(MACPORTS_CONFIG) {
        config_home().join("herdr-core")
    } else {
        config.parent().expect("config file has a dir").to_path_buf()
    }
}

impl Paths {
    pub fn config_dir(&self) -> PathBuf {
        config_dir_with(&self.config, || {
            let (_, config_home) = crate::platform::data_dirs();
            xdg("XDG_CONFIG_HOME", config_home)
        })
    }

    pub fn from_env() -> Result<Paths, RpcError> {
        let session = session(std::env::var("HC_SESSION").ok())?;
        let (state_home, config_home) = crate::platform::data_dirs();
        let state = xdg("XDG_STATE_HOME", state_home).join("herdr-core").join(&session);
        let config = config_path(config_home);
        // Where sockets go (Windows: the named pipe namespace), and their name prefix.
        let (run, prefix) = crate::platform::endpoints(&state);
        // HC_SOCKET, else `socket` in config, else the runtime dir. The holder sits beside it.
        let chosen = std::env::var_os("HC_SOCKET")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| crate::config::load(&config).ok()?.socket.map(PathBuf::from));
        let (socket, holder_socket) = match chosen {
            Some(socket) => (socket.clone(), socket.with_extension("holder.sock")),
            None => (run.join(format!("{prefix}{session}.sock")), run.join(format!("{prefix}{session}.holder.sock"))),
        };
        // Holders listen on `<holder_socket minus .sock>.<id>.sock`: the longest path.
        let longest = holder_socket.as_os_str().len() + 1 + HOLDER_ID;
        let max = crate::platform::MAX_SOCKET_PATH;
        if socket.as_os_str().len().max(longest) > max {
            return Err(RpcError::new(
                "usage",
                format!(
                    "the socket path for session {session:?} is too long here ({longest} bytes; this system allows {max})"
                ),
                "use a shorter HC_SESSION (or socket in the config)",
            ));
        }
        Ok(Paths { socket, holder_socket, config, state })
    }

    pub fn create_dirs(&self) -> std::io::Result<()> {
        use crate::platform::private_dir;
        private_dir(&self.state)?;
        private_dir(self.socket.parent().expect("socket has a parent"))?;
        private_dir(self.holder_socket.parent().expect("socket has a parent"))
    }
}

/// A state file, or the empty default only when it doesn't exist yet: an
/// unreadable or broken one is an error, never silently replaced.
pub fn read_state<T: serde::de::DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    let at = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io::Error::other(at(&e))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(io::Error::new(e.kind(), at(&e))),
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_with(path, bytes, crate::platform::open_state_temp, true)
}

pub(crate) fn write_secret(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_with(path, bytes, crate::platform::open_secret_temp, true)
}

pub(crate) fn write_secret_nosync(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_with(path, bytes, crate::platform::open_secret_temp, false)
}

fn write_with(
    path: &Path,
    bytes: &[u8],
    open: impl FnOnce(&Path) -> io::Result<std::fs::File>,
    sync: bool,
) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = open(&tmp)?;
    file.write_all(bytes)?;
    if sync {
        file.sync_all()?;
    }
    drop(file);
    std::fs::rename(tmp, path)
}

/// Hex digits in a holder's socket name.
pub const HOLDER_ID: usize = 8;

pub(crate) fn session_name() -> Result<String, RpcError> {
    session(std::env::var("HC_SESSION").ok())
}

/// The session name goes into folder and pipe names. Spaces around it are
/// dropped (cmd's `set X=a & ...` keeps the one before `&`); characters a
/// path can't hold are refused.
fn session(raw: Option<String>) -> Result<String, RpcError> {
    let name = raw.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("default");
    if name == "." || name == ".." || name.chars().any(|c| c.is_control() || r#"/\:*?"<>|"#.contains(c)) {
        return Err(RpcError::new(
            "usage",
            format!("HC_SESSION {name:?} can't be a folder name"),
            "use letters, digits, - _ .",
        ));
    }
    Ok(name.into())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn only_a_missing_state_file_starts_fresh() {
        let dir = std::env::temp_dir().join(format!("hc-state-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("unreadable.json")).unwrap();
        assert_eq!(super::read_state::<Vec<u32>>(&dir.join("missing.json")).unwrap(), Vec::<u32>::new());
        let err = super::read_state::<Vec<u32>>(&dir.join("unreadable.json")).unwrap_err();
        assert!(err.to_string().contains("unreadable.json"), "{err}");
        super::write_atomic(&dir.join("broken.json"), b"[1,").unwrap();
        assert!(super::read_state::<Vec<u32>>(&dir.join("broken.json")).is_err());
        super::write_atomic(&dir.join("ok.json"), b"[1,2]").unwrap();
        assert_eq!(super::read_state::<Vec<u32>>(&dir.join("ok.json")).unwrap(), [1, 2]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_user_config_wins_over_macports_and_a_missing_one_keeps_the_xdg_path() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let temp = TempDir(std::env::temp_dir().join(format!("hc-config-path-{}-{stamp}", std::process::id())));
        let root = &temp.0;
        let config_home = root.join("xdg");
        let macports = root.join("macports/config.toml");
        let xdg_config = config_home.join("herdr-core").join("config.toml");

        // Neither exists: the XDG path is returned and a missing file means defaults.
        assert_eq!(super::config_path_with(config_home.clone(), Some(&macports)), xdg_config);

        // Only the MacPorts system config exists.
        std::fs::create_dir_all(macports.parent().unwrap()).unwrap();
        std::fs::write(&macports, "notes = false\n").unwrap();
        assert_eq!(super::config_path_with(config_home.clone(), Some(&macports)), macports);

        // A directory at the user config path is not a config file.
        let dir_case = root.join("dir-case");
        let dir_config = dir_case.join("herdr-core/config.toml");
        std::fs::create_dir_all(&dir_config).unwrap();
        assert_eq!(super::config_path_with(dir_case, Some(&macports)), macports);

        // A user config wins over the system one; no MacPorts candidate behaves the same.
        std::fs::create_dir_all(xdg_config.parent().unwrap()).unwrap();
        std::fs::write(&xdg_config, "notes = true\n").unwrap();
        assert_eq!(super::config_path_with(config_home.clone(), Some(&macports)), xdg_config);
        assert_eq!(super::config_path_with(config_home, None), xdg_config);
    }

    #[test]
    fn templates_stay_beside_the_user_config_when_macports_supplies_the_config_file() {
        let config_home = PathBuf::from("/home/test/.config");
        assert_eq!(
            super::config_dir_with(Path::new(super::MACPORTS_CONFIG), || config_home.clone()),
            config_home.join("herdr-core")
        );
        let user = config_home.join("herdr-core").join("config.toml");
        assert_eq!(
            super::config_dir_with(&user, || panic!("user config does not need the XDG fallback")),
            config_home.join("herdr-core")
        );
    }

    #[test]
    fn a_session_name_is_trimmed_and_must_fit_in_a_path() {
        let s = |raw: Option<&str>| super::session(raw.map(Into::into)).ok();
        assert_eq!(s(Some("smoke ")).as_deref(), Some("smoke"), "cmd's set keeps the space");
        assert_eq!(s(None).as_deref(), Some("default"));
        assert_eq!(s(Some("  ")).as_deref(), Some("default"));
        assert_eq!(s(Some("MyTest")).as_deref(), Some("MyTest"), "names that worked keep working");
        for bad in ["a/b", r"a\b", "a:b", "..", "a\tb"] {
            assert_eq!(s(Some(bad)), None, "{bad:?}");
        }
    }
}
