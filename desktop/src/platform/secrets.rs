//! Secrets the owner typed (the voice service's API key): in the system
//! keyring when there is one, else a file only the owner can read.
//!
//! Linux speaks the freedesktop Secret Service (GNOME Keyring, KWallet's
//! compatibility service, KeePassXC) over the session bus, into the default
//! collection, and never raises an unlock prompt. macOS speaks Keychain
//! Services (`Security.framework`) with `kSecUseAuthenticationUIFail` so
//! locked or inaccessible items never pop up an unlock prompt. On either
//! platform, a locked or unavailable keyring falls back to
//! `<config>/secrets/<name>` with mode `0600` inside a `0700` directory.
//! Other platforms use that file directly. Every call blocks briefly; call it
//! off the UI thread.

use std::path::PathBuf;

/// Where a secret ended up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Store {
    Keyring,
    File,
}

fn file(name: &str) -> Option<PathBuf> {
    let (config, _) = super::directories().ok()?;
    Some(config.join("secrets").join(name))
}

/// Keep `secret` under `name`, replacing what was there. An empty secret
/// removes it.
pub fn save(name: &str, secret: &str) -> Result<Store, String> {
    if secret.is_empty() {
        delete(name);
        return Ok(Store::File);
    }
    if keyring::save(name, secret) {
        // One place only: a stale file copy must not outlive the keyring's.
        if let Some(path) = file(name) {
            let _ = std::fs::remove_file(path);
        }
        return Ok(Store::Keyring);
    }
    let path = file(name).ok_or("no configuration directory")?;
    write_private(&path, secret).map_err(|err| err.to_string())?;
    Ok(Store::File)
}

/// The secret under `name`, from the keyring, else the file.
pub fn load(name: &str) -> Option<String> {
    keyring::load(name).or_else(|| {
        std::fs::read_to_string(file(name)?)
            .ok()
            .map(|s| s.trim_end_matches('\n').to_string())
            .filter(|s| !s.is_empty())
    })
}

/// Where the secret under `name` is kept, if anywhere.
pub fn locate(name: &str) -> Option<Store> {
    if keyring::load(name).is_some() {
        return Some(Store::Keyring);
    }
    file(name).filter(|p| p.is_file()).map(|_| Store::File)
}

pub fn delete(name: &str) {
    keyring::delete(name);
    if let Some(path) = file(name) {
        let _ = std::fs::remove_file(path);
    }
}

fn write_private(path: &std::path::Path, secret: &str) -> std::io::Result<()> {
    super::write_private_atomic(path, secret.as_bytes())
}

#[cfg(target_os = "linux")]
mod keyring {
    use std::collections::HashMap;
    use std::time::Duration;

    use zbus::{Connection, Proxy};
    use zbus::{ObjectPath, OwnedObjectPath, Variant as Value};

    const SERVICE: &str = "org.freedesktop.secrets";
    const ROOT: &str = "/org/freedesktop/secrets";
    const ROOT_IFACE: &str = "org.freedesktop.Secret.Service";
    const APP: &str = "muqun-desktop";

    type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);

    fn block<T>(job: impl std::future::Future<Output = zbus::Result<T>>) -> Option<T> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        runtime.block_on(async {
            match tokio::time::timeout(Duration::from_secs(3), job).await {
                Ok(Ok(value)) => Some(value),
                Ok(Err(err)) => {
                    tracing::debug!("secret service: {err}");
                    None
                }
                Err(_) => None,
            }
        })
    }

    fn attributes(name: &str) -> HashMap<&str, &str> {
        HashMap::from([("application", APP), ("name", name)])
    }

    async fn session(conn: &Connection) -> zbus::Result<(Proxy<'static>, OwnedObjectPath)> {
        let service = Proxy::new(conn, SERVICE, ROOT, ROOT_IFACE).await?;
        // "plain": the session bus is the owner's own; nothing to negotiate.
        let (_, session): (zbus::OwnedVariant, OwnedObjectPath) = service
            .call("OpenSession", &("plain", Value::from("")))
            .await?;
        Ok((service, session))
    }

    pub fn save(name: &str, secret: &str) -> bool {
        block(async {
            let conn = Connection::session().await?;
            let (service, session) = session(&conn).await?;
            let collection: OwnedObjectPath = service.call("ReadAlias", &("default",)).await?;
            if collection.as_str() == "/" {
                return Err(zbus::Error::Failure("no default keyring".into()));
            }
            let props = Proxy::new(
                &conn,
                SERVICE,
                collection.as_str().to_owned(),
                "org.freedesktop.Secret.Collection",
            )
            .await?;
            if props.get_property::<bool>("Locked").await.unwrap_or(true) {
                return Err(zbus::Error::Failure("the keyring is locked".into()));
            }
            let mut properties: HashMap<&str, Value<'_>> = HashMap::new();
            properties.insert(
                "org.freedesktop.Secret.Item.Label",
                Value::from(format!("Muqun Desktop: {name}")),
            );
            properties.insert(
                "org.freedesktop.Secret.Item.Attributes",
                Value::from(attributes(name)),
            );
            let value: Secret = (
                session,
                Vec::new(),
                secret.as_bytes().to_vec(),
                "text/plain".into(),
            );
            let (_item, prompt): (OwnedObjectPath, OwnedObjectPath) =
                props.call("CreateItem", &(properties, value, true)).await?;
            if prompt.as_str() != "/" {
                return Err(zbus::Error::Failure("the keyring wants a prompt".into()));
            }
            Ok(())
        })
        .is_some()
    }

    async fn items(service: &Proxy<'_>, name: &str) -> zbus::Result<Vec<OwnedObjectPath>> {
        let (unlocked, _locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) =
            service.call("SearchItems", &(attributes(name),)).await?;
        Ok(unlocked)
    }

    pub fn load(name: &str) -> Option<String> {
        block(async {
            let conn = Connection::session().await?;
            let (service, session) = session(&conn).await?;
            let found = items(&service, name).await?;
            let Some(first) = found.first() else {
                return Ok(None);
            };
            let paths: Vec<ObjectPath<'_>> = vec![first.as_ref()];
            let secrets: HashMap<OwnedObjectPath, Secret> = service
                .call("GetSecrets", &(paths, session.as_ref()))
                .await?;
            Ok(secrets
                .into_values()
                .next()
                .and_then(|(_, _, value, _)| String::from_utf8(value).ok()))
        })
        .flatten()
    }

    pub fn delete(name: &str) {
        block(async {
            let conn = Connection::session().await?;
            let (service, _) = session(&conn).await?;
            for item in items(&service, name).await? {
                let item = Proxy::new(
                    &conn,
                    SERVICE,
                    item.as_str().to_owned(),
                    "org.freedesktop.Secret.Item",
                )
                .await?;
                let _: OwnedObjectPath = item.call("Delete", &()).await?;
            }
            Ok(())
        });
    }
}

#[cfg(target_os = "macos")]
mod keyring {
    use std::ffi::c_void;
    use std::ptr;

    const SERVICE: &str = "muqun-desktop";
    const ERR_SEC_SUCCESS: i32 = 0;
    const ERR_SEC_DUPLICATE_ITEM: i32 = -25299;
    const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    type CfTypeRef = *const c_void;
    type CfStringRef = *const c_void;
    type CfDataRef = *const c_void;
    type CfDictionaryRef = *const c_void;

    #[repr(C)]
    struct CfCallbacks {
        _private: [u8; 0],
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFBooleanTrue: CfTypeRef;
        static kCFTypeDictionaryKeyCallBacks: CfCallbacks;
        static kCFTypeDictionaryValueCallBacks: CfCallbacks;

        fn CFRelease(cf: CfTypeRef);
        fn CFGetTypeID(cf: CfTypeRef) -> usize;
        fn CFStringCreateWithBytes(
            alloc: CfTypeRef,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> CfStringRef;
        fn CFDataCreate(alloc: CfTypeRef, bytes: *const u8, length: isize) -> CfDataRef;
        fn CFDataGetTypeID() -> usize;
        fn CFDataGetLength(data: CfDataRef) -> isize;
        fn CFDataGetBytePtr(data: CfDataRef) -> *const u8;
        fn CFDictionaryCreate(
            alloc: CfTypeRef,
            keys: *const CfTypeRef,
            values: *const CfTypeRef,
            num_values: isize,
            key_callbacks: *const CfCallbacks,
            value_callbacks: *const CfCallbacks,
        ) -> CfDictionaryRef;
    }

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        static kSecClass: CfStringRef;
        static kSecClassGenericPassword: CfStringRef;
        static kSecAttrService: CfStringRef;
        static kSecAttrAccount: CfStringRef;
        static kSecAttrLabel: CfStringRef;
        static kSecValueData: CfStringRef;
        static kSecReturnData: CfStringRef;
        static kSecMatchLimit: CfStringRef;
        static kSecMatchLimitOne: CfStringRef;
        static kSecUseAuthenticationUI: CfStringRef;
        static kSecUseAuthenticationUIFail: CfStringRef;

        fn SecItemAdd(attributes: CfDictionaryRef, result: *mut CfTypeRef) -> i32;
        fn SecItemCopyMatching(query: CfDictionaryRef, result: *mut CfTypeRef) -> i32;
        fn SecItemUpdate(query: CfDictionaryRef, attributes_to_update: CfDictionaryRef) -> i32;
        fn SecItemDelete(query: CfDictionaryRef) -> i32;
    }

    struct CfOwned(CfTypeRef);

    impl CfOwned {
        fn new(raw: CfTypeRef) -> Option<Self> {
            (!raw.is_null()).then_some(Self(raw))
        }

        fn as_ptr(&self) -> CfTypeRef {
            self.0
        }
    }

    impl Drop for CfOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an owned CoreFoundation object created or retained for us.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_string(s: &str) -> Option<CfOwned> {
        let len = isize::try_from(s.len()).ok()?;
        // SAFETY: `s.as_ptr()` is valid for `len` UTF-8 bytes during the call.
        let raw = unsafe {
            CFStringCreateWithBytes(ptr::null(), s.as_ptr(), len, CF_STRING_ENCODING_UTF8, 0)
        };
        CfOwned::new(raw)
    }

    fn cf_data(bytes: &[u8]) -> Option<CfOwned> {
        let len = isize::try_from(bytes.len()).ok()?;
        // SAFETY: `bytes.as_ptr()` is valid for `len` bytes during the call.
        let raw = unsafe { CFDataCreate(ptr::null(), bytes.as_ptr(), len) };
        CfOwned::new(raw)
    }

    fn cf_dict(entries: &[(CfTypeRef, CfTypeRef)]) -> Option<CfOwned> {
        let keys: Vec<CfTypeRef> = entries.iter().map(|(k, _)| *k).collect();
        let values: Vec<CfTypeRef> = entries.iter().map(|(_, v)| *v).collect();
        let count = isize::try_from(entries.len()).ok()?;
        // SAFETY: `keys` and `values` hold `count` valid CoreFoundation object pointers.
        let raw = unsafe {
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                count,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        };
        CfOwned::new(raw)
    }

    pub fn save(name: &str, secret: &str) -> bool {
        let Some(service) = cf_string(SERVICE) else {
            return false;
        };
        let Some(account) = cf_string(name) else {
            return false;
        };
        let Some(label) = cf_string(&format!("Muqun Desktop: {name}")) else {
            return false;
        };
        let Some(data) = cf_data(secret.as_bytes()) else {
            return false;
        };

        // SAFETY: Keychain constants are immutable framework globals and all
        // `CfOwned` values remain alive across the `SecItem*` calls.
        unsafe {
            let Some(add_attrs) = cf_dict(&[
                (kSecClass, kSecClassGenericPassword),
                (kSecAttrService, service.as_ptr()),
                (kSecAttrAccount, account.as_ptr()),
                (kSecAttrLabel, label.as_ptr()),
                (kSecValueData, data.as_ptr()),
                (kSecUseAuthenticationUI, kSecUseAuthenticationUIFail),
            ]) else {
                return false;
            };
            let status = SecItemAdd(add_attrs.as_ptr(), ptr::null_mut());
            if status == ERR_SEC_SUCCESS {
                return true;
            }
            if status != ERR_SEC_DUPLICATE_ITEM {
                tracing::debug!(status, "macOS keychain add failed");
                return false;
            }

            let Some(query) = cf_dict(&[
                (kSecClass, kSecClassGenericPassword),
                (kSecAttrService, service.as_ptr()),
                (kSecAttrAccount, account.as_ptr()),
                (kSecUseAuthenticationUI, kSecUseAuthenticationUIFail),
            ]) else {
                return false;
            };
            let Some(update_attrs) = cf_dict(&[
                (kSecAttrLabel, label.as_ptr()),
                (kSecValueData, data.as_ptr()),
            ]) else {
                return false;
            };
            let update_status = SecItemUpdate(query.as_ptr(), update_attrs.as_ptr());
            if update_status != ERR_SEC_SUCCESS {
                tracing::debug!(status = update_status, "macOS keychain update failed");
                return false;
            }
            true
        }
    }

    pub fn load(name: &str) -> Option<String> {
        let service = cf_string(SERVICE)?;
        let account = cf_string(name)?;

        // SAFETY: Keychain constants are immutable framework globals and `result`
        // is wrapped in `CfOwned` immediately on success.
        unsafe {
            let query = cf_dict(&[
                (kSecClass, kSecClassGenericPassword),
                (kSecAttrService, service.as_ptr()),
                (kSecAttrAccount, account.as_ptr()),
                (kSecReturnData, kCFBooleanTrue),
                (kSecMatchLimit, kSecMatchLimitOne),
                (kSecUseAuthenticationUI, kSecUseAuthenticationUIFail),
            ])?;
            let mut result: CfTypeRef = ptr::null();
            let status = SecItemCopyMatching(query.as_ptr(), &mut result);
            let owned = CfOwned::new(result);
            if status != ERR_SEC_SUCCESS {
                return None;
            }
            let data = owned?;
            if CFGetTypeID(data.as_ptr()) != CFDataGetTypeID() {
                return None;
            }
            let len = CFDataGetLength(data.as_ptr());
            if len <= 0 {
                return None;
            }
            let ptr = CFDataGetBytePtr(data.as_ptr());
            if ptr.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr, len as usize);
            String::from_utf8(slice.to_vec())
                .ok()
                .filter(|s| !s.is_empty())
        }
    }

    pub fn delete(name: &str) {
        let Some(service) = cf_string(SERVICE) else {
            return;
        };
        let Some(account) = cf_string(name) else {
            return;
        };
        // SAFETY: Keychain constants are immutable framework globals.
        unsafe {
            if let Some(query) = cf_dict(&[
                (kSecClass, kSecClassGenericPassword),
                (kSecAttrService, service.as_ptr()),
                (kSecAttrAccount, account.as_ptr()),
                (kSecUseAuthenticationUI, kSecUseAuthenticationUIFail),
            ]) {
                let _ = SecItemDelete(query.as_ptr());
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod keyring {
    pub fn save(_: &str, _: &str) -> bool {
        false
    }
    pub fn load(_: &str) -> Option<String> {
        None
    }
    pub fn delete(_: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn write_private_sets_owner_only_dir_and_file_permissions() {
        let root = std::env::temp_dir().join(format!("muqun-secrets-{}", uuid::Uuid::new_v4()));
        let dir = root.join("secrets");
        let path = dir.join("voice");

        write_private(&path, "sk-test-secret").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "sk-test-secret");
        assert_eq!(crate::platform::unix_mode(&dir), Some(0o700));
        assert_eq!(crate::platform::unix_mode(&path), Some(0o600));

        let _ = std::fs::remove_dir_all(&root);
    }
}
