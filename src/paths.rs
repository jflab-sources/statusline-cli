use std::path::PathBuf;

pub fn home() -> PathBuf {
    crate::platform::home()
}

pub fn root() -> PathBuf {
    home().join(".jflab-ai/statusline")
}

pub fn config_path() -> PathBuf {
    root().join("config.json")
}

pub fn dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("JFLAB_STATUSLINE_DIR") {
        return PathBuf::from(dir);
    }
    root().join("run")
}

pub fn socket() -> PathBuf {
    dir().join("daemon.sock")
}

pub fn lock() -> PathBuf {
    dir().join("daemon.lock")
}

pub fn log() -> PathBuf {
    dir().join("daemon.log")
}
