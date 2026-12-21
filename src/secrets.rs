use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use chrono::Utc;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::namo_home;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvEntry {
    pub secret: bool,
    pub value: String,
    pub nonce: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EnvStoreFile {
    pub revision: u64,
    pub entries: BTreeMap<String, EnvEntry>,
}

pub struct EnvStore {
    instance: String,
    store_path: PathBuf,
    key_path: PathBuf,
}

impl EnvStore {
    pub fn open(instance: &str) -> Result<Self> {
        let home = namo_home()?;
        let inst_dir = home.join("instances").join(instance);
        fs::create_dir_all(&inst_dir)?;
        set_dir_mode_700(&inst_dir);
        Ok(Self {
            instance: instance.to_string(),
            store_path: inst_dir.join("env.json"),
            key_path: home.join("master.key"),
        })
    }

    fn load_key(&self) -> Result<[u8; 32]> {
        let raw = fs::read_to_string(&self.key_path)?;
        B64.decode(raw.trim())
            .context("corrupted ~/.namo/master.key")?
            .try_into()
            .map_err(|_| anyhow::anyhow!("master.key has invalid length"))
    }

    fn load_or_create_key(&self) -> Result<[u8; 32]> {
        if self.key_path.try_exists()? {
            return self.load_key();
        }
        let mut key = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut key);
        if let Some(parent) = self.key_path.parent() {
            fs::create_dir_all(parent)?;
        }
        write_mode_600(&self.key_path, &B64.encode(key))?;
        Ok(key)
    }

    pub fn load_file(&self) -> Result<EnvStoreFile> {
        if !self.store_path.exists() {
            return Ok(EnvStoreFile::default());
        }
        let raw = fs::read_to_string(&self.store_path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn set(&self, key: &str, value: &str, plain: bool) -> Result<u64> {
        if key.trim().is_empty() || key.contains('=') {
            bail!("invalid environment variable name: {key}");
        }
        let mut file = self.load_file()?;
        let entry = if plain {
            EnvEntry {
                secret: false,
                value: value.to_string(),
                nonce: None,
                updated_at: Utc::now().to_rfc3339(),
            }
        } else {
            let master = self.load_or_create_key()?;
            let cipher = ChaCha20Poly1305::new((&master).into());
            let mut nonce_bytes = [0u8; 12];
            rand::thread_rng().fill_bytes(&mut nonce_bytes);
            let ciphertext = cipher
                .encrypt(Nonce::from_slice(&nonce_bytes), value.as_bytes())
                .map_err(|_| anyhow::anyhow!("encryption failed"))?;
            EnvEntry {
                secret: true,
                value: B64.encode(ciphertext),
                nonce: Some(B64.encode(nonce_bytes)),
                updated_at: Utc::now().to_rfc3339(),
            }
        };
        file.revision += 1;
        file.entries.insert(key.to_string(), entry);
        write_mode_600(&self.store_path, &serde_json::to_string_pretty(&file)?)?;
        Ok(file.revision)
    }

    pub fn unset(&self, key: &str) -> Result<bool> {
        let mut file = self.load_file()?;
        let existed = file.entries.remove(key).is_some();
        if existed {
            file.revision += 1;
            write_mode_600(&self.store_path, &serde_json::to_string_pretty(&file)?)?;
        }
        Ok(existed)
    }

    pub fn resolve_all(&self) -> Result<HashMap<String, String>> {
        let file = self.load_file()?;
        let mut out = HashMap::new();
        if file.entries.is_empty() {
            return Ok(out);
        }
        let mut cipher_opt: Option<ChaCha20Poly1305> = None;
        for (k, entry) in file.entries {
            if !entry.secret {
                out.insert(k, entry.value);
            } else {
                let cipher = match &cipher_opt {
                    Some(c) => c,
                    None => {
                        let master = self.load_key()?;
                        cipher_opt = Some(ChaCha20Poly1305::new((&master).into()));
                        cipher_opt.as_ref().unwrap()
                    }
                };
                let nonce_b64 = entry
                    .nonce
                    .as_deref()
                    .context("missing nonce for encrypted env entry")?;
                let nonce_bytes = B64.decode(nonce_b64)?;
                let ct = B64.decode(&entry.value)?;
                let pt = cipher
                    .decrypt(Nonce::from_slice(&nonce_bytes), ct.as_ref())
                    .map_err(|_| anyhow::anyhow!("failed to decrypt env var {k}"))?;
                out.insert(k, String::from_utf8(pt)?);
            }
        }
        Ok(out)
    }

    pub fn instance(&self) -> &str {
        &self.instance
    }
}

pub fn write_mode_600(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub fn set_dir_mode_700(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolving_encrypted_env_never_replaces_a_missing_master_key() {
        let tmp = tempfile::tempdir().unwrap();
        let store = EnvStore {
            instance: "test".into(),
            store_path: tmp.path().join("env.json"),
            key_path: tmp.path().join("master.key"),
        };
        store.set("EXAMPLE", "fixture", false).unwrap();
        fs::remove_file(&store.key_path).unwrap();
        assert!(store.resolve_all().is_err());
        assert!(!store.key_path.exists());
    }

    #[test]
    fn roundtrips_encrypted_and_plain_env() {
        let tmp = tempfile::tempdir().unwrap();
        let store = EnvStore {
            instance: "test".into(),
            store_path: tmp.path().join("env.json"),
            key_path: tmp.path().join("master.key"),
        };
        store.set("SECRET_TOKEN", "super-secret-value", false).unwrap();
        store.set("BASE_URL", "https://example.com", true).unwrap();

        let raw = fs::read_to_string(&store.store_path).unwrap();
        assert!(!raw.contains("super-secret-value"));
        assert!(raw.contains("https://example.com"));

        let resolved = store.resolve_all().unwrap();
        assert_eq!(resolved.get("SECRET_TOKEN").unwrap(), "super-secret-value");
        assert_eq!(resolved.get("BASE_URL").unwrap(), "https://example.com");
    }
}
