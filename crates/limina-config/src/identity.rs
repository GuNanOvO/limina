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
        let tls = load_or_create_tls(config_dir)?;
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

fn load_or_create_tls(config_dir: &Path) -> Result<TlsIdentity, ConfigError> {
    let cert_path = config_dir.join(TLS_CERT_FILE);
    let key_path = config_dir.join(TLS_KEY_FILE);
    if cert_path.exists() && key_path.exists() {
        let cert = fs::read(&cert_path)?;
        let key = fs::read(&key_path)?;
        set_private_mode(&key_path, 0o600)?;
        return Ok(TlsIdentity::from_parts(cert, key));
    }
    let tls = TlsIdentity::generate()?;
    write_private(&cert_path, tls.cert_der())?;
    write_private(&key_path, tls.key_der())?;
    Ok(tls)
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), ConfigError> {
    fs::create_dir_all(path)?;
    set_private_mode(path, 0o700)?;
    Ok(())
}

pub(crate) fn write_private(path: &Path, contents: &[u8]) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let temp = path.with_extension("tmp");
    let _ = fs::remove_file(&temp);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(&temp, path)?;
    set_private_mode(path, 0o600)?;
    Ok(())
}

pub(crate) fn set_private_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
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
