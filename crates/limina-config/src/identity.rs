use super::*;

/// Long-lived Ed25519 identity. The secret is only loaded from a private file.
pub struct Identity {
    signing: SigningKey,
    peer_id: PeerId,
    tls: TlsIdentity,
}

impl Identity {
    pub fn load_or_create(config_dir: &Path) -> Result<Self, ConfigError> {
        ensure_private_dir(config_dir)?;
        let _state_lock = lock_config_dir(config_dir)?;
        let path = config_dir.join(IDENTITY_FILE);
        let signing = if path.exists() {
            let text = fs::read_to_string(&path)?;
            let bytes = hex_decode(text.trim())?;
            if bytes.len() != 32 {
                return Err(ConfigError::InvalidKey);
            }
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&bytes);
            let signing = SigningKey::from_bytes(&seed);
            seed.fill(0);
            set_private_mode(&path, 0o600)?;
            signing
        } else {
            let mut seed = Zeroizing::new([0u8; 32]);
            getrandom::getrandom(&mut seed[..]).map_err(|_| ConfigError::Random)?;
            let signing = SigningKey::from_bytes(&seed);
            let mut serialized = hex_encode(seed.as_ref()).into_bytes();
            serialized.push(b'\n');
            write_private(&path, &serialized)?;
            serialized.fill(0);
            signing
        };
        let peer_id = derive_peer_id(&signing.verifying_key().to_bytes());
        let tls = load_or_create_tls(config_dir, &signing)?;
        Ok(Self {
            signing,
            peer_id,
            tls,
        })
    }

    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing.sign(message).to_bytes()
    }

    pub fn tls(&self) -> &TlsIdentity {
        &self.tls
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("peer_id", &self.peer_id)
            .finish_non_exhaustive()
    }
}

fn derive_peer_id(public_key: &[u8; 32]) -> PeerId {
    peer_id_from_public_key(public_key)
}

/// A token that exists only in the current boot's runtime directory. The
/// boot id guards against a stale runtime directory after a reboot.
#[derive(Debug, Clone)]
pub struct BootPermit {
    path: PathBuf,
}

impl BootPermit {
    pub fn new(runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            path: runtime_dir.into().join(ENABLED_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn enable(&self, uid: u32, boot_id: &str) -> Result<(), ConfigError> {
        if boot_id.is_empty() || boot_id.chars().any(char::is_whitespace) {
            return Err(ConfigError::InvalidPermit);
        }
        let contents = format!("{uid} {boot_id}\n");
        write_private(&self.path, contents.as_bytes())
    }

    pub fn is_enabled(&self, uid: u32, boot_id: &str) -> bool {
        let Ok(contents) = fs::read_to_string(&self.path) else {
            return false;
        };
        let mut fields = contents.split_whitespace();
        let (Some(stored_uid), Some(stored_boot), None) =
            (fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        stored_uid.parse::<u32>() == Ok(uid) && stored_boot == boot_id
    }

    pub fn disable(&self) -> Result<(), ConfigError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(ConfigError::Io(err)),
        }
    }
}

pub fn boot_id() -> Result<String, ConfigError> {
    #[cfg(target_os = "linux")]
    {
        let id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        let id = id.trim();
        if id.is_empty() {
            return Err(ConfigError::MissingBootId);
        }
        Ok(id.to_owned())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(ConfigError::MissingBootId)
    }
}

fn load_or_create_tls(config_dir: &Path, signing: &SigningKey) -> Result<TlsIdentity, ConfigError> {
    let cert_path = config_dir.join(TLS_CERT_FILE);
    let key_path = config_dir.join(TLS_KEY_FILE);
    let public_key = signing.verifying_key().to_bytes();
    let expected_peer_id = derive_peer_id(&public_key);
    let stored_cert = match fs::read(&cert_path) {
        Ok(cert) => Some(cert),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    let had_cert = stored_cert.is_some();
    if let Some(cert) = stored_cert {
        let valid = limina_tls::verify_self_signed_ed25519_cert(&cert).is_ok_and(
            |(peer_id, cert_public)| peer_id == expected_peer_id && cert_public == public_key,
        );
        if valid {
            set_private_mode(&cert_path, 0o600)?;
            let legacy_key_existed = remove_legacy_tls_key(&key_path)?;
            if legacy_key_existed {
                log_tls_migration(config_dir);
            }
            let generated = TlsIdentity::from_ed25519_key(signing.to_bytes())?;
            return Ok(TlsIdentity::from_parts(cert, generated.key_der().to_vec()));
        }
    }

    let tls = TlsIdentity::from_ed25519_key(signing.to_bytes())?;
    write_private(&cert_path, tls.cert_der())?;
    let legacy_key_existed = remove_legacy_tls_key(&key_path)?;
    if had_cert || legacy_key_existed {
        log_tls_migration(config_dir);
    }
    Ok(tls)
}

fn remove_legacy_tls_key(path: &Path) -> Result<bool, ConfigError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn log_tls_migration(config_dir: &Path) {
    eprintln!(
        "limina-config: migrated legacy TLS identity in {} to a self-signed Ed25519 certificate derived from identity.key; peer_id unchanged, independent tls.key removed",
        config_dir.display()
    );
}

/// Secure a directory before any private state or logs are created in it.
/// On Windows this also verifies that an existing tree is not attacker-owned.
pub fn secure_directory(path: &Path) -> Result<(), ConfigError> {
    ensure_private_dir(path)
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), ConfigError> {
    #[cfg(windows)]
    {
        reject_reparse_point(path)?;
        if path.exists() {
            ensure_windows_owner_trusted(path)?;
        }
    }
    fs::create_dir_all(path)?;
    set_private_mode(path, 0o700)?;
    #[cfg(windows)]
    harden_windows_children(path)?;
    Ok(())
}

pub(crate) fn write_private(path: &Path, contents: &[u8]) -> Result<(), ConfigError> {
    write_private_for_process(path, contents, std::process::id())
}

thread_local! {
    static HELD_STATE_LOCKS: std::cell::RefCell<std::collections::HashMap<PathBuf, usize>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Exclusive lock shared by every config file in a config directory. It is
/// re-entrant on the current thread, so a multi-store operation can hold it
/// across nested PeerStore/NetworkStore calls without deadlocking.
pub struct ConfigStateLock {
    key: Option<PathBuf>,
    file: Option<File>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for ConfigStateLock {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        let release = HELD_STATE_LOCKS.with(|locks| {
            let mut locks = locks.borrow_mut();
            match locks.get_mut(&key) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                Some(_) => {
                    locks.remove(&key);
                    true
                }
                None => true,
            }
        });
        if release && let Some(file) = self.file.take() {
            let _ = fs2::FileExt::unlock(&file);
        }
    }
}

/// Acquire the shared config-directory lock for a file in that directory.
pub fn lock_config_state(path: impl AsRef<Path>) -> Result<ConfigStateLock, ConfigError> {
    let path = path.as_ref();
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    lock_config_dir(parent)
}

/// Acquire the shared config-directory lock for `config_dir`.
pub fn lock_config_dir(config_dir: impl AsRef<Path>) -> Result<ConfigStateLock, ConfigError> {
    let config_dir = config_dir.as_ref();
    let config_dir = if config_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        config_dir
    };
    ensure_private_dir(config_dir)?;
    let canonical_dir = fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
    let lock_path = canonical_dir.join(STATE_LOCK_FILE);
    let already_held = HELD_STATE_LOCKS.with(|locks| {
        let mut locks = locks.borrow_mut();
        if let Some(count) = locks.get_mut(&lock_path) {
            *count += 1;
            true
        } else {
            false
        }
    });
    if already_held {
        return Ok(ConfigStateLock {
            key: Some(lock_path),
            file: None,
            _not_send: std::marker::PhantomData,
        });
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&lock_path)?;
    file.lock_exclusive()?;
    set_private_mode(&lock_path, 0o600)?;
    HELD_STATE_LOCKS.with(|locks| {
        locks.borrow_mut().insert(lock_path.clone(), 1);
    });
    Ok(ConfigStateLock {
        key: Some(lock_path),
        file: Some(file),
        _not_send: std::marker::PhantomData,
    })
}

/// Writes through `name.tmp.<pid>` so two processes never share a temporary
/// path. The PID is part of the wire-visible name on purpose: a second
/// process writing the same store must not delete or rename our temporary.
fn write_private_for_process(path: &Path, contents: &[u8], pid: u32) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let temp = temp_path(path, pid);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = open_temp(&temp, &options)?;
    let written = file.write_all(contents).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = written {
        let _ = fs::remove_file(&temp);
        return Err(err.into());
    }
    // Protect the completed temp before it becomes visible under the final
    // name; a failure must not leave a secret with inherited access.
    #[cfg(windows)]
    if let Err(err) = set_private_mode(&temp, 0o600) {
        let _ = fs::remove_file(&temp);
        return Err(err.into());
    }
    if let Err(err) = rename_with_retry(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(err.into());
    }
    set_private_mode(path, 0o600)?;
    Ok(())
}

fn temp_path(path: &Path, pid: u32) -> PathBuf {
    let mut name = path
        .file_name()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "limina".into());
    name.push(format!(".tmp.{pid}"));
    path.with_file_name(name)
}

/// A second writer in this process can hold the same `<pid>` temporary for a
/// few milliseconds. Wait for it to rename before treating the file as the
/// leftover of a process that crashed with a recycled PID.
fn open_temp(temp: &Path, options: &OpenOptions) -> Result<File, ConfigError> {
    const ATTEMPTS: u32 = 20;
    let mut attempt = 0;
    loop {
        match options.open(temp) {
            Ok(file) => return Ok(file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                attempt += 1;
                if attempt < ATTEMPTS {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                }
                fs::remove_file(temp)?;
                return options.open(temp).map_err(ConfigError::Io);
            }
            Err(err) => return Err(err.into()),
        }
    }
}

fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    const ATTEMPTS: u32 = 10;
    #[cfg(not(windows))]
    const ATTEMPTS: u32 = 1;
    let mut attempt = 1;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if attempt < ATTEMPTS && is_retryable_rename_error(&err) => {
                // Windows antivirus/indexers can briefly hold the destination
                // open; the rename reports a sharing violation that clears.
                std::thread::sleep(std::time::Duration::from_millis(10));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn is_retryable_rename_error(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(
            err.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock
        )
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

pub(crate) fn set_private_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(windows)]
    {
        let _ = mode;
        set_windows_private_acl(path)?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

/// Replaces the DACL with owner (current user), SYSTEM, and — for
/// directories — Administrators. The owner is changed first and `/reset`
/// removes every pre-existing explicit ACE, so an attacker cannot retain
/// access by owning a pre-created `%ProgramData%\Limina` directory.
#[cfg(windows)]
fn set_windows_private_acl(path: &Path) -> io::Result<()> {
    let is_dir = fs::metadata(path)?.is_dir();
    let inherit = if is_dir { "(OI)(CI)(F)" } else { "(F)" };
    let owner = current_user_sid().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot resolve the process user SID for a private ACL",
        )
    })?;
    let mut grants = vec![
        format!("*{owner}:{inherit}"),
        format!("*S-1-5-18:{inherit}"),
    ];
    if is_dir {
        grants.push(format!("*S-1-5-32-544:{inherit}"));
    }
    run_icacls(path, owner, &grants)
}

#[cfg(windows)]
fn reject_reparse_point(path: &Path) -> Result<(), ConfigError> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_symlink()
                || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 =>
        {
            Err(ConfigError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing to secure a reparse point: {}", path.display()),
            )))
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// A private tree may be created by the MSI (owner Administrators), by the
/// service (SYSTEM), or by the user in portable mode (current user). Anything
/// else is an attacker-controlled pre-creation and must fail closed.
#[cfg(windows)]
fn ensure_windows_owner_trusted(path: &Path) -> Result<(), ConfigError> {
    let owner = path_owner_sid(path)?;
    let current = current_user_sid();
    let trusted = current == Some(owner.as_str()) || owner == "S-1-5-18" || owner == "S-1-5-32-544";
    if trusted {
        Ok(())
    } else {
        Err(ConfigError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is owned by untrusted SID {owner}; refusing to load private state",
                path.display()
            ),
        )))
    }
}

#[cfg(windows)]
fn harden_windows_children(path: &Path) -> Result<(), ConfigError> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let child = entry.path();
        reject_reparse_point(&child)?;
        ensure_windows_owner_trusted(&child)?;
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            set_private_mode(&child, 0o700)?;
            harden_windows_children(&child)?;
        } else if metadata.is_file() {
            set_private_mode(&child, 0o600)?;
        }
    }
    Ok(())
}

/// Reads the current owner SID from an object's security descriptor.
#[cfg(windows)]
fn path_owner_sid(path: &Path) -> io::Result<String> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID};

    let name: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `name` is NUL-terminated; the out pointers are writable and the
    // returned descriptor is released with LocalFree below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let mut string: *mut u16 = null_mut();
    // SAFETY: `owner` points into the live descriptor and `string` is writable.
    let converted = unsafe { ConvertSidToStringSidW(owner, &mut string) };
    let result = if converted == 0 {
        Err(io::Error::last_os_error())
    } else if string.is_null() {
        Err(io::Error::other("owner SID conversion returned no string"))
    } else {
        // SAFETY: ConvertSidToStringSidW returned a NUL-terminated allocation.
        Ok(unsafe { wide_pointer_to_string(string) })
    };
    if !string.is_null() {
        // SAFETY: ConvertSidToStringSidW allocated this string.
        unsafe { LocalFree(string.cast()) };
    }
    if !descriptor.is_null() {
        // SAFETY: GetNamedSecurityInfoW allocated this descriptor.
        unsafe { LocalFree(descriptor.cast()) };
    }
    result
}

#[cfg(windows)]
unsafe fn wide_pointer_to_string(value: *const u16) -> String {
    let mut len = 0;
    // SAFETY: the caller guarantees a NUL-terminated SID string.
    while unsafe { *value.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: the first `len` units are initialized and live for this call.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(value, len) })
}

/// Resolves the process token user once.
#[cfg(windows)]
fn current_user_sid() -> Option<&'static str> {
    use std::sync::LazyLock;
    static SID: LazyLock<Option<String>> = LazyLock::new(|| {
        let system_root = std::env::var_os("SystemRoot")?;
        let whoami = Path::new(&system_root).join("System32").join("whoami.exe");
        let output = std::process::Command::new(whoami)
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        let sid = text.rsplit('"').nth(1)?.trim();
        sid.starts_with("S-1-").then(|| sid.to_owned())
    });
    SID.as_deref()
}

#[cfg(windows)]
fn run_icacls(path: &Path, owner: &str, grants: &[String]) -> io::Result<()> {
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let icacls = system_root.join("System32").join("icacls.exe");

    let mut set_owner = std::process::Command::new(&icacls);
    set_owner
        .arg(path)
        .arg("/setowner")
        .arg(format!("*{owner}"));
    run_icacls_command(set_owner, path)?;

    // `/reset` replaces the DACL with inherited defaults and removes every
    // pre-existing explicit ACE. The next command then drops those inherited
    // ACEs and installs only the intended grants.
    let mut reset = std::process::Command::new(&icacls);
    reset.arg(path).arg("/reset");
    run_icacls_command(reset, path)?;

    let mut protect = std::process::Command::new(&icacls);
    protect.arg(path).arg("/inheritance:r");
    for grant in grants {
        protect.arg("/grant:r").arg(grant);
    }
    run_icacls_command(protect, path)
}

#[cfg(windows)]
fn run_icacls_command(mut command: std::process::Command, path: &Path) -> io::Result<()> {
    let output = command.output()?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    Err(io::Error::other(format!(
        "icacls could not protect {}: {}",
        path.display(),
        detail.trim()
    )))
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

pub(crate) fn hex_decode(input: &str) -> Result<Vec<u8>, ConfigError> {
    if input.len() % 2 != 0 {
        return Err(ConfigError::InvalidHex);
    }
    let mut output = Vec::with_capacity(input.len() / 2);
    let bytes = input.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let high = hex_nibble(bytes[index])?;
        let low = hex_nibble(bytes[index + 1])?;
        output.push((high << 4) | low);
        index += 2;
    }
    Ok(output)
}

pub(crate) fn hex_nibble(byte: u8) -> Result<u8, ConfigError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(ConfigError::InvalidHex),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_path_is_unique_per_process_and_target() {
        let first = temp_path(Path::new("/cfg/identity.key"), 42);
        let second = temp_path(Path::new("/cfg/identity.key"), 43);
        let other = temp_path(Path::new("/cfg/peers.toml"), 42);
        assert_ne!(first, second);
        assert_ne!(first, other);
        assert_eq!(first, temp_path(Path::new("/cfg/identity.key"), 42));
        assert_eq!(
            first.file_name().and_then(|name| name.to_str()),
            Some("identity.key.tmp.42")
        );
        assert_eq!(first.parent(), Some(Path::new("/cfg")));
    }

    #[test]
    fn write_private_reclaims_a_stale_temp_for_the_same_pid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("identity.key");
        let stale = temp_path(&target, std::process::id());
        fs::write(&stale, b"stale").expect("stale temp");
        write_private(&target, b"fresh").expect("write");
        assert_eq!(fs::read(&target).expect("target"), b"fresh");
        assert!(!stale.exists());
    }

    #[test]
    fn writes_from_different_pids_leave_no_temporaries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("identity.key");
        write_private_for_process(&target, b"one", 1001).expect("first write");
        write_private_for_process(&target, b"two", 1002).expect("second write");
        assert_eq!(fs::read(&target).expect("target"), b"two");
        assert!(!temp_path(&target, 1001).exists());
        assert!(!temp_path(&target, 1002).exists());
    }
}
