use super::*;

/// Long-lived Ed25519 identity. The secret is only loaded from a private file.
pub struct Identity {
    signing: SigningKey,
    peer_id: PeerId,
    tls: TlsIdentity,
}

impl Identity {
    pub fn load_or_create(config_dir: &Path) -> Result<Self, ConfigError> {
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
    let stale_key_path = config_dir.join("tls.key");
    match fs::symlink_metadata(&stale_key_path) {
        Ok(_) => return Err(ConfigError::InvalidCertificate),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let public_key = signing.verifying_key().to_bytes();
    let expected_peer_id = derive_peer_id(&public_key);
    match fs::symlink_metadata(&cert_path) {
        Ok(_) => {
            let cert = fs::read(&cert_path)?;
            let valid = limina_tls::verify_self_signed_ed25519_cert(&cert).is_ok_and(
                |(peer_id, cert_public)| peer_id == expected_peer_id && cert_public == public_key,
            );
            if !valid {
                return Err(ConfigError::InvalidCertificate);
            }
            set_private_mode(&cert_path, 0o600)?;
            let generated = TlsIdentity::from_ed25519_key(signing.to_bytes())?;
            Ok(TlsIdentity::from_parts(cert, generated.key_der().to_vec()))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let tls = TlsIdentity::from_ed25519_key(signing.to_bytes())?;
            write_private(&cert_path, tls.cert_der())?;
            Ok(tls)
        }
        Err(err) => Err(err.into()),
    }
}

/// Secure a directory before any private state or logs are created in it.
/// On Windows this also verifies that an existing tree is not attacker-owned.
pub fn secure_directory(path: &Path) -> Result<(), ConfigError> {
    ensure_private_dir(path)?;
    #[cfg(windows)]
    harden_windows_tree_once(path)?;
    Ok(())
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), ConfigError> {
    #[cfg(windows)]
    {
        harden_windows_directory_once(path)?;
        return Ok(());
    }
    #[cfg(not(windows))]
    {
        fs::create_dir_all(path)?;
        set_private_mode(path, 0o700)?;
        Ok(())
    }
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
    let canonical_before =
        fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
    let lock_key_before = canonical_before.join(STATE_LOCK_FILE);
    let already_held = HELD_STATE_LOCKS.with(|locks| {
        let mut locks = locks.borrow_mut();
        if let Some(count) = locks.get_mut(&lock_key_before) {
            *count += 1;
            true
        } else {
            false
        }
    });
    if already_held {
        return Ok(ConfigStateLock {
            key: Some(lock_key_before),
            file: None,
            _not_send: std::marker::PhantomData,
        });
    }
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
    let lock_existed = lock_path.exists();
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&lock_path)?;
    file.lock_exclusive()?;
    if !lock_existed {
        set_private_mode(&lock_path, 0o600)?;
    }
    HELD_STATE_LOCKS.with(|locks| {
        locks.borrow_mut().insert(lock_path.clone(), 1);
    });
    Ok(ConfigStateLock {
        key: Some(lock_path),
        file: Some(file),
        _not_send: std::marker::PhantomData,
    })
}

/// Writes through `name.tmp.<pid>.<seq>` so same-process threads and other
/// processes never share a temporary path. The PID and sequence are part of
/// the wire-visible name on purpose: a second writer must not delete or rename
/// our temporary.
fn write_private_for_process(path: &Path, contents: &[u8], pid: u32) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let seq = TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp = temp_path(path, pid, seq);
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
    #[cfg(not(windows))]
    set_private_mode(path, 0o600)?;
    Ok(())
}

static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn temp_path(path: &Path, pid: u32, seq: u64) -> PathBuf {
    let mut name = path
        .file_name()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "limina".into());
    name.push(format!(".tmp.{pid}.{seq}"));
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
/// directories — Administrators using native Win32 security descriptors.
/// No subprocesses are spawned, and the protected DACL removes every inherited
/// or pre-existing explicit ACE.
#[cfg(windows)]
fn set_windows_private_acl(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
        SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID,
    };

    let is_dir = fs::metadata(path)?.is_dir();
    let owner = current_user_sid().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot resolve the process user SID for a private ACL",
        )
    })?;
    let sddl = private_acl_sddl(owner, is_dir);
    let sddl: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `sddl` is NUL-terminated and `descriptor` is writable; the
    // returned descriptor is released with LocalFree below.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    };
    if converted == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = (|| -> io::Result<()> {
        let mut owner_sid: PSID = null_mut();
        let mut owner_defaulted = 0;
        // SAFETY: `descriptor` is a live security descriptor and output
        // pointers are writable.
        if unsafe { GetSecurityDescriptorOwner(descriptor, &mut owner_sid, &mut owner_defaulted) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut dacl_present = 0;
        let mut dacl: *mut windows_sys::Win32::Security::ACL = null_mut();
        let mut dacl_defaulted = 0;
        // SAFETY: `descriptor` is live; the API writes the DACL pointer into
        // `dacl` for the lifetime of the descriptor.
        if unsafe {
            GetSecurityDescriptorDacl(
                descriptor,
                &mut dacl_present,
                &mut dacl,
                &mut dacl_defaulted,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if dacl_present == 0 || dacl.is_null() {
            return Err(io::Error::other("private ACL descriptor had no DACL"));
        }
        let name: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let security_info = OWNER_SECURITY_INFORMATION
            | DACL_SECURITY_INFORMATION
            | PROTECTED_DACL_SECURITY_INFORMATION;
        // SAFETY: all pointers reference live buffers for the duration of the
        // call and the object name is NUL-terminated.
        let status = unsafe {
            SetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                security_info,
                owner_sid,
                null_mut(),
                dacl,
                null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    })();
    // SAFETY: ConvertStringSecurityDescriptorToSecurityDescriptorW allocated
    // this descriptor with LocalAlloc.
    unsafe { LocalFree(descriptor.cast()) };
    result
}

#[cfg(any(windows, test))]
fn private_acl_sddl(owner: &str, is_dir: bool) -> String {
    let inherit = if is_dir { "OICI" } else { "" };
    let mut sddl = format!("O:{owner}D:P(A;{inherit};FA;;;{owner})(A;{inherit};FA;;;SY)");
    if is_dir {
        sddl.push_str(&format!("(A;{inherit};FA;;;BA)"));
    }
    sddl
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
fn harden_windows_directory_once(path: &Path) -> Result<(), ConfigError> {
    use std::collections::HashSet;
    use std::sync::{LazyLock, Mutex};
    static SECURED_DIRECTORIES: LazyLock<Mutex<HashSet<PathBuf>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));
    if path.exists() {
        let key = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if SECURED_DIRECTORIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&key)
        {
            return Ok(());
        }
        reject_reparse_point(path)?;
        ensure_windows_owner_trusted(path)?;
        set_private_mode(path, 0o700)?;
        SECURED_DIRECTORIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key);
        return Ok(());
    }
    fs::create_dir_all(path)?;
    reject_reparse_point(path)?;
    ensure_windows_owner_trusted(path)?;
    set_private_mode(path, 0o700)?;
    let key = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    SECURED_DIRECTORIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key);
    Ok(())
}

/// Process-startup validation and ACL repair for an existing private tree.
/// Uses native Win32 descriptor APIs once per tree, never `icacls.exe` and
/// never on a hot path.
#[cfg(windows)]
fn harden_windows_tree_once(path: &Path) -> Result<(), ConfigError> {
    use std::collections::HashSet;
    use std::sync::{LazyLock, Mutex};
    static SECURED_TREES: LazyLock<Mutex<HashSet<PathBuf>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));
    let key = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if SECURED_TREES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&key)
    {
        return Ok(());
    }
    let mut visited = HashSet::new();
    harden_windows_tree(path, &mut visited)?;
    SECURED_TREES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key);
    Ok(())
}

#[cfg(windows)]
fn harden_windows_tree(
    path: &Path,
    visited: &mut std::collections::HashSet<PathBuf>,
) -> Result<(), ConfigError> {
    reject_reparse_point(path)?;
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canonical) {
        return Ok(());
    }
    ensure_windows_owner_trusted(path)?;
    let is_dir = fs::metadata(path)?.is_dir();
    set_private_mode(path, if is_dir { 0o700 } else { 0o600 })?;
    if is_dir {
        for entry in fs::read_dir(path)? {
            harden_windows_tree(&entry?.path(), visited)?;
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

/// Resolves the process token user SID once without spawning a subprocess.
#[cfg(windows)]
fn current_user_sid() -> Option<&'static str> {
    use std::sync::LazyLock;
    static SID: LazyLock<Option<String>> = LazyLock::new(|| resolve_current_user_sid().ok());
    SID.as_deref()
}

#[cfg(windows)]
fn resolve_current_user_sid() -> io::Result<String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = null_mut();
    // SAFETY: `token` is a writable out pointer and the process handle is a
    // pseudo-handle valid for the current process.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = (|| -> io::Result<String> {
        let mut needed = 0u32;
        // SAFETY: the first call with a null buffer queries the required size.
        let _ = unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed) };
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
        // SAFETY: `buffer` is aligned and has at least `needed` writable bytes.
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetTokenInformation wrote a TOKEN_USER into the aligned
        // buffer above and it remains live while borrowed here.
        let user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
        let mut string: *mut u16 = null_mut();
        // SAFETY: `user.User.Sid` points into the live token buffer.
        if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut string) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let text = if string.is_null() {
            Err(io::Error::other("user SID conversion returned no string"))
        } else {
            // SAFETY: ConvertSidToStringSidW returned a NUL-terminated string.
            Ok(unsafe { wide_pointer_to_string(string) })
        };
        if !string.is_null() {
            // SAFETY: ConvertSidToStringSidW allocated this string.
            unsafe { LocalFree(string.cast()) };
        }
        text
    })();
    // SAFETY: `token` was opened by OpenProcessToken above.
    unsafe { CloseHandle(token) };
    result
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
    fn config_lock_is_reentrant_across_directory_and_state_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let peers = dir.path().join("peers.toml");
        let outer = lock_config_dir(dir.path()).expect("outer directory lock");
        let nested_dir = lock_config_dir(dir.path()).expect("nested directory lock");
        let nested_file = lock_config_state(&peers).expect("nested state file lock");
        drop(nested_file);
        drop(nested_dir);
        drop(outer);
        let reacquired = lock_config_dir(dir.path()).expect("lock after full release");
        drop(reacquired);
    }

    #[test]
    fn temp_path_is_unique_per_process_sequence_and_target() {
        let first = temp_path(Path::new("/cfg/identity.key"), 42, 1);
        let second = temp_path(Path::new("/cfg/identity.key"), 43, 1);
        let third = temp_path(Path::new("/cfg/identity.key"), 42, 2);
        let other = temp_path(Path::new("/cfg/peers.toml"), 42, 1);
        assert_ne!(first, second);
        assert_ne!(first, third);
        assert_ne!(first, other);
        assert_eq!(
            first.file_name().and_then(|name| name.to_str()),
            Some("identity.key.tmp.42.1")
        );
        assert_eq!(first.parent(), Some(Path::new("/cfg")));
    }

    #[test]
    fn concurrent_private_writes_use_unique_temporaries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("identity.key");
        let handles: Vec<_> = (0..8u32)
            .map(|index| {
                let target = target.clone();
                std::thread::spawn(move || {
                    write_private(&target, format!("value-{index}").as_bytes())
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("writer thread").expect("write");
        }
        let contents = fs::read_to_string(&target).expect("target");
        assert!(contents.starts_with("value-"), "{contents}");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover temporaries: {leftovers:?}");
    }

    #[test]
    fn writes_from_different_pids_leave_no_temporaries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("identity.key");
        write_private_for_process(&target, b"one", 1001).expect("first write");
        write_private_for_process(&target, b"two", 1002).expect("second write");
        assert_eq!(fs::read(&target).expect("target"), b"two");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover temporaries: {leftovers:?}");
    }

    #[test]
    fn private_acl_sddl_emits_well_formed_file_and_directory_aces() {
        let owner = "S-1-5-21-1-2-3-500";
        assert_eq!(
            private_acl_sddl(owner, false),
            format!("O:{owner}D:P(A;;FA;;;{owner})(A;;FA;;;SY)")
        );
        assert_eq!(
            private_acl_sddl(owner, true),
            format!(
                "O:{owner}D:P(A;OICI;FA;;;{owner})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
            )
        );
    }
}
