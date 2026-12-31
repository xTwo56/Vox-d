use nix::{
    NixPath,
    errno::Errno,
    fcntl::{Flock, FlockArg, OFlag, openat},
    sys::stat::{Mode, mkdirat},
    unistd::geteuid,
};
use std::{
    fs::{File, Metadata},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    },
    path::{Component, Path},
};

pub(crate) struct Instance {
    pub directory: File,
    _lock: Flock<File>,
}

pub(crate) fn runtime_path() -> Result<std::path::PathBuf, String> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|path| !path.is_empty())
        .map(Into::into)
        .ok_or_else(|| "XDG_RUNTIME_DIR must be set for daemon mode".into())
}

pub(crate) fn directory(runtime: &Path, create: bool) -> Result<File, String> {
    if !runtime.is_absolute()
        || runtime
            .components()
            .any(|part| part == Component::ParentDir)
    {
        return Err("XDG_RUNTIME_DIR must be an absolute path without '..'".into());
    }
    let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let runtime_dir = (|| {
        let mut dir = open(None, "/", dir_flags, Mode::empty())?;
        for part in runtime.components() {
            if let Component::Normal(name) = part {
                dir = open(Some(&dir), name, dir_flags, Mode::empty())?;
            }
        }
        Ok::<_, Errno>(dir)
    })()
    .map_err(|err| format!("open XDG_RUNTIME_DIR {}: {err}", runtime.display()))?;
    validate(&runtime_dir, runtime, 0o700, Metadata::is_dir)?;

    let app = runtime.join("voxd");
    if create {
        match mkdirat(Some(runtime_dir.as_raw_fd()), "voxd", Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => (),
            Err(err) => return Err(format!("create daemon directory {}: {err}", app.display())),
        }
    }
    let app_dir = open(Some(&runtime_dir), "voxd", dir_flags, Mode::empty())
        .map_err(|err| format!("open daemon directory {}: {err}", app.display()))?;
    validate(&app_dir, &app, 0o700, Metadata::is_dir)?;

    Ok(app_dir)
}

pub(crate) fn acquire_at(runtime: &Path) -> Result<Instance, String> {
    let app_dir = directory(runtime, true)?;
    let path = runtime.join("voxd/daemon.lock");
    let lock = open(
        Some(&app_dir),
        "daemon.lock",
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )
    .map_err(|err| format!("open daemon lock {}: {err}", path.display()))?;
    validate(&lock, &path, 0o600, |meta| {
        meta.is_file() && meta.nlink() == 1
    })?;
    let lock =
        Flock::lock(lock, FlockArg::LockExclusiveNonblock).map_err(|(_, err)| match err {
            Errno::EWOULDBLOCK => format!(
                "a Vox-d daemon is already running (lock held at {})",
                path.display()
            ),
            _ => format!("acquire daemon lock {}: {err}", path.display()),
        })?;
    Ok(Instance {
        directory: app_dir,
        _lock: lock,
    })
}

fn open(
    parent: Option<&File>,
    path: &(impl NixPath + ?Sized),
    flags: OFlag,
    mode: Mode,
) -> nix::Result<File> {
    let fd = openat(parent.map(AsRawFd::as_raw_fd), path, flags, mode)?;
    // SAFETY: openat returned a fresh descriptor, owned by this File.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn validate(
    file: &File,
    path: &Path,
    mode: u32,
    expected_type: impl FnOnce(&Metadata) -> bool,
) -> Result<(), String> {
    let metadata = file
        .metadata()
        .map_err(|err| format!("inspect {}: {err}", path.display()))?;
    if !expected_type(&metadata) {
        return Err(format!(
            "invalid file type or link count for {}",
            path.display()
        ));
    }
    if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o7777 != mode {
        return Err(format!(
            "{} must be owned by the effective user with permissions {mode:04o}",
            path.display()
        ));
    }
    Ok(())
}
