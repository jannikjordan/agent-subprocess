//! The Windows recipes: Claude's install.cmd and OpenAI's PowerShell command.

use super::verify::{
    self, Context, Destination, destination_failure, fixture, system_tool,
};
use super::{Recipe, transport};
use crate::failure::Failure;
use crate::platform::{self, TemporaryDirectory};
use crate::process::{Spec, Stop};
use crate::providers::Provider;
use crate::user_cli::filesystem::{Identity, identity};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::OnceLock;
use tokio::time::{Duration, Instant};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

/// Variables of the account that cmd.exe, PowerShell and the installers read.
/// Every other value of the child environment is a constant or verified.
const PASSED: &[&str] = &[
    "TEMP",
    "TMP",
    "SystemDrive",
    "windir",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_ARCHITEW6432",
];

#[derive(Clone)]
pub(super) struct Account {
    pub(super) home: PathBuf,
    /// %LOCALAPPDATA%, where the Codex installer puts its `bin` junction.
    local: PathBuf,
}

/// A tool of the Windows system directory. A debug fixture stands in for
/// PowerShell, which would reach the vendor, and can hide any tool.
fn tool(name: &str) -> PathBuf {
    if let Some((root, _)) = fixture() {
        if root.join(format!("{name}.missing")).exists() {
            return root.join("missing").join(name);
        }
        if name == "powershell.exe" {
            return root.join(name);
        }
    }
    match name {
        "powershell.exe" => system_tool(r"WindowsPowerShell\v1.0\powershell.exe"),
        _ => system_tool(name),
    }
}

/// The constant command of a recipe. A bare script name would not start:
/// `NoDefaultCurrentDirectoryInExePath` stops cmd.exe searching its folder.
fn command(recipe: &Recipe) -> Vec<OsString> {
    let (program, arguments) = match recipe.script {
        Some(name) => (
            "cmd.exe",
            vec!["/d".into(), "/c".into(), format!(r".\{name}")],
        ),
        None => (
            "powershell.exe",
            vec![
                "-NoProfile".into(),
                "-ExecutionPolicy".into(),
                "ByPass".into(),
                "-c".into(),
                format!("irm {} | iex", recipe.source),
            ],
        ),
    };
    std::iter::once(tool(program).into_os_string())
        .chain(arguments.into_iter().map(OsString::from))
        .collect()
}

fn token_elevated() -> io::Result<bool> {
    let token = platform::process_token(TOKEN_QUERY)?;
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut needed = 0;
    // SAFETY: the token is open and the buffer has the size passed.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            std::ptr::from_mut(&mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(elevation.TokenIsElevated != 0)
}

fn elevated() -> bool {
    // CI runners are elevated, so a debug fixture states the elevation itself.
    #[cfg(debug_assertions)]
    if fixture().is_some() {
        return crate::hooks::enabled("AGENT_SUBPROCESS_CORE_TEST_INSTALL_ELEVATED");
    }
    token_elevated().unwrap_or(true)
}

pub(super) fn unavailable(recipe: &Recipe) -> Option<&'static str> {
    if elevated() {
        return Some("elevated_context");
    }
    let tools: &[&str] = match recipe.script {
        Some(_) => &["cmd.exe", "curl.exe", "certutil.exe"],
        None => &["powershell.exe", "certutil.exe"],
    };
    if !tools.iter().all(|name| tool(name).is_file()) {
        return Some("missing_prerequisite");
    }
    None
}

fn account() -> Result<Account, Failure> {
    let home = platform::home_directory()
        .filter(|path| path.is_absolute())
        .and_then(|path| platform::resolve(&path).ok())
        .ok_or_else(|| {
            Failure::new(
                "installer_unavailable",
                "The installer needs the current account home.",
            )
            .with_reason("unsafe_home")
        })?;
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map_or_else(
            || home.join(r"AppData\Local"),
            |path| platform::resolve_lenient(&path),
        );
    Ok(Account { home, local })
}

pub(super) async fn prerequisites(
    provider: Provider,
    stop: &Stop,
    deadline: Instant,
) -> Result<Account, Failure> {
    let deadline = deadline.min(Instant::now() + Duration::from_secs(3));
    let account = verify::bounded("installer-home", stop, deadline, account).await?;
    if super::recipe(provider).script.is_some() {
        let system = system_tool("");
        let ctx = Context {
            cwd: &system,
            env: verify::environment(&account.home),
            stop,
            deadline,
        };
        ctx.require_bounded_curl(
            Failure::new("installer_unavailable", "The host needs curl 8.4 or newer.")
                .with_reason("missing_prerequisite"),
        )
        .await?;
    }
    Ok(account)
}

pub(super) fn destination(provider: Provider, account: &Account) -> Destination {
    let home = &account.home;
    let launcher = match provider {
        Provider::Claude => home.join(r".local\bin\claude.exe"),
        Provider::Codex => account.local.join(r"Programs\OpenAI\Codex\bin\codex.exe"),
    };
    let root = verify::official_root(provider, home, &home.join(".codex"));
    Destination {
        launcher,
        root: verify::bound_root(&root, provider == Provider::Claude),
    }
}

/// The path a link's stored target names.
fn target_path(link: &Path, target: &Path) -> PathBuf {
    // A mount point keeps its target in the NT namespace, and a symlink may
    // name one relative to its own folder.
    match target.to_str().and_then(|text| text.strip_prefix(r"\??\")) {
        Some(rest) => PathBuf::from(format!(r"\\?\{rest}")),
        None => link.parent().map_or_else(|| target.into(), |parent| parent.join(target)),
    }
}

/// Where `path` leads: its existing part fully resolved, then the missing rest,
/// following every link on the way. None when that cannot be told.
fn leads_to(path: &Path, links: u8) -> Option<PathBuf> {
    let mut existing = path;
    let mut missing = Vec::new();
    let real = loop {
        match fs::canonicalize(existing) {
            Ok(real) => break real,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        match fs::symlink_metadata(existing) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target = target_path(existing, &fs::read_link(existing).ok()?);
                break leads_to(&target, links.checked_sub(1)?)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A `..` has no file name, so the missing rest holds none.
                missing.push(existing.file_name()?);
                existing = existing.parent()?;
            }
            _ => return None,
        }
    };
    Some(missing.iter().rev().fold(real, |path, name| path.join(name)))
}

/// A junction of the Codex installer: absent, a plain folder, or one that leads
/// into one of `inside`.
fn own_junction(link: &Path, inside: &[&Path]) -> Result<(), Failure> {
    match fs::symlink_metadata(link) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(metadata) if metadata.file_type().is_symlink() => leads_to(link, 8)
            .filter(|end| inside.iter().any(|folder| end.starts_with(folder)))
            .map(drop)
            .ok_or_else(destination_failure),
        _ => Err(destination_failure()),
    }
}

impl Destination {
    pub(super) fn check_roots(&self, account: &Account) -> Result<(), Failure> {
        let folder = self.launcher.parent().ok_or_else(destination_failure)?;
        // Claude's launcher is the binary itself, so its root is that file.
        let single_file = self
            .launcher
            .file_name()
            .zip(self.root.file_name())
            .is_some_and(|(launcher, root)| launcher.eq_ignore_ascii_case(root));
        if single_file {
            verify::plain_folders(&account.home, folder)?;
            return match fs::symlink_metadata(&self.launcher) {
                Ok(metadata) if metadata.is_file() => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                _ => Err(destination_failure()),
            };
        }
        let home = &account.home;
        let releases = verify::official_root(Provider::Codex, home, &home.join(".codex"));
        let standalone = releases.parent().ok_or_else(destination_failure)?;
        verify::plain_folders(home, &releases)?;
        verify::plain_folders(&account.local, folder.parent().ok_or_else(destination_failure)?)?;
        let current = standalone.join("current");
        own_junction(&current, &[&self.root])?;
        // An interrupted switch leaves `bin` pointing through a missing `current`.
        let absent = fs::symlink_metadata(&current)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            .then(|| platform::canonical_lenient(&current));
        let inside: Vec<&Path> = std::iter::once(self.root.as_path())
            .chain(absent.as_deref())
            .collect();
        own_junction(folder, &inside)
    }
}

pub(super) async fn preflight(
    destination: &Destination,
    _provider: Provider,
    account: &Account,
    stop: &Stop,
    deadline: Instant,
) -> Result<(), Failure> {
    let (destination, account) = (destination.clone(), account.clone());
    verify::bounded("installer-destination", stop, deadline, move || {
        destination.check_roots(&account)
    })
    .await
}

pub(super) fn installer_environment(
    provider: Provider,
    account: &Account,
) -> Vec<(OsString, OsString)> {
    let mut env = verify::environment(&account.home);
    let mut set = |name: &str, value: OsString| env.push((name.into(), value));
    set("LOCALAPPDATA", account.local.clone().into());
    set(
        "APPDATA",
        std::env::var_os("APPDATA")
            .unwrap_or_else(|| account.home.join(r"AppData\Roaming").into()),
    );
    set("ComSpec", system_tool("cmd.exe").into());
    set("PATHEXT", ".COM;.EXE;.BAT;.CMD".into());
    set("OS", "Windows_NT".into());
    for name in PASSED {
        if let Some(value) = std::env::var_os(name) {
            set(name, value);
        }
    }
    if provider == Provider::Codex {
        set("CODEX_NON_INTERACTIVE", "1".into());
        // Without it PowerShell also loads modules from the user's Documents.
        let modules = system_tool(r"WindowsPowerShell\v1.0\Modules");
        set("PSModulePath", modules.into());
    }
    env
}

/// A share path, which cmd.exe cannot keep as its working directory.
fn is_unc(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    )
}

/// The temporary folder, or one below %LOCALAPPDATA% when that is remote.
fn scratch_in(
    temporary: io::Result<TemporaryDirectory>,
    local: &Path,
    remote: impl Fn(&Path) -> bool,
) -> Result<TemporaryDirectory, Failure> {
    let temporary = temporary.map_err(|_| transport::failed())?;
    if !remote(temporary.path()) {
        return Ok(temporary);
    }
    let base = local.join("Temp");
    fs::create_dir_all(&base).map_err(|_| transport::failed())?;
    // Checked where it resolved to: a junction there may lead to a share.
    TemporaryDirectory::new_within(base)
        .ok()
        .filter(|folder| !remote(folder.path()))
        .ok_or_else(transport::failed)
}

pub(super) fn scratch(account: &Account) -> Result<TemporaryDirectory, Failure> {
    scratch_in(TemporaryDirectory::new(), &account.local, is_unc)
}

/// Open the script so that others can read it, and nothing can write, rename
/// or delete it while the handle lives.
fn hold(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// The downloaded script. curl writes it, so it is held only once it is there,
/// and the file must still be the one created.
pub(super) struct Script {
    pub(super) path: PathBuf,
    created: Identity,
    held: OnceLock<File>,
}

impl Script {
    pub(super) fn new(path: PathBuf) -> Result<Self, Failure> {
        let created = File::options()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|file| identity(&file))
            .map_err(|_| transport::failed())?;
        Ok(Self {
            path,
            created,
            held: OnceLock::new(),
        })
    }

    pub(super) fn seal(&self) -> Result<(), Failure> {
        let file = self.created_file()?;
        self.held.set(file).map_err(|_| transport::failed())
    }

    /// The file at the script's path, held, when it is the one created.
    fn created_file(&self) -> Result<File, Failure> {
        hold(&self.path)
            .and_then(|file| Ok((identity(&file)? == self.created, file)))
            .ok()
            .and_then(|(same, file)| same.then_some(file))
            .ok_or_else(transport::failed)
    }

    pub(super) fn truncate(&self) -> Result<(), Failure> {
        File::create(&self.path)
            .map(drop)
            .map_err(|_| transport::failed())
    }

    /// The length of the script.
    pub(super) fn check(&self) -> Result<u64, Failure> {
        self.created_file()?
            .metadata()
            .map(|metadata| metadata.len())
            .map_err(|_| transport::failed())
    }
}

impl Context<'_> {
    /// Run the recipe's command. PowerShell fetches its script itself.
    pub(super) async fn execute(&self, recipe: &Recipe, _script: &Path) -> Result<(), Failure> {
        verify::vendor_command(
            Spec {
                argv: command(recipe),
                cwd: self.cwd.into(),
                env: self.env.clone(),
                label: hook_label!("installer-script"),
            },
            self.stop,
            self.deadline,
        )
        .await
    }
}

#[cfg(test)]
mod tests;
