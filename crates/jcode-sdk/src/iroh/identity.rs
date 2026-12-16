use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use iroh::{EndpointId, SecretKey};

/// The persisted key for an iroh endpoint. Never print or share the secret.
pub struct IrohIdentity(SecretKey);

impl IrohIdentity {
    /// Read `$JCODE_HOME/iroh/secret.key`, creating it on first use. Concurrent
    /// first users of the same home converge on the same key.
    pub fn load_or_create(home: &Path) -> Result<Self> {
        let dir = home.join("iroh");
        fs::create_dir_all(&dir).context("create iroh identity directory")?;
        let path = dir.join("secret.key");
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    temp.as_file()
                        .set_permissions(fs::Permissions::from_mode(0o600))?;
                }
                let key = SecretKey::generate();
                temp.write_all(&key.to_bytes())?;
                temp.as_file().sync_all()?;
                match temp.persist_noclobber(&path) {
                    Ok(_) => return Ok(Self(key)),
                    Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                        options.open(&path)?
                    }
                    Err(error) => return Err(error.error).context("publish iroh secret.key"),
                }
            }
            Err(error) => return Err(error).context("open iroh secret.key"),
        };
        Self::read(file)
    }

    fn read(mut file: File) -> Result<Self> {
        let metadata = file.metadata()?;
        ensure!(metadata.is_file(), "iroh secret.key is not a regular file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                metadata.permissions().mode() & 0o777 == 0o600,
                "iroh secret.key must have mode 0600"
            );
        }
        let mut key = [0; 32];
        file.read_exact(&mut key).context("read iroh secret.key")?;
        ensure!(
            file.read(&mut [0])? == 0,
            "iroh secret.key must be 32 bytes"
        );
        Ok(Self(SecretKey::from_bytes(&key)))
    }

    pub fn endpoint_id(&self) -> EndpointId {
        self.0.public()
    }

    pub fn into_secret_key(self) -> SecretKey {
        self.0
    }
}

#[cfg(all(test, unix))]
#[test]
fn identity_is_stable_and_refuses_an_exposed_key() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let first = IrohIdentity::load_or_create(home.path()).unwrap();
    let next = IrohIdentity::load_or_create(home.path()).unwrap();
    assert_eq!(first.endpoint_id(), next.endpoint_id());
    let path = home.path().join("iroh/secret.key");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(IrohIdentity::load_or_create(home.path()).is_err());
}
