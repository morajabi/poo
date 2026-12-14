//! User-named keychain references. Values never appear in arguments or diagnostics.
use anyhow::{anyhow, bail, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference(String);
impl Reference {
    pub fn parse(s: &str) -> Result<Self> {
        let name = s.strip_prefix("keychain:").ok_or_else(|| anyhow!("invalid secret reference"))?;
        if name.is_empty() || name.len() > 200 || !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_./".contains(&c)) {
            bail!("invalid secret reference");
        }
        Ok(Self(name.into()))
    }
    pub fn as_string(&self) -> String { format!("keychain:{}", self.0) }
    #[cfg(target_os = "macos")]
    fn service(&self) -> String { format!("com.poo.secret.{}", self.0) }
}

pub trait Store {
    fn get(&self, reference: &Reference) -> Result<Option<Vec<u8>>>;
    /// Add only: never replace a user-managed item.
    fn set(&self, reference: &Reference, value: &[u8]) -> Result<()>;
    fn present(&self, reference: &Reference) -> Result<bool>;
}
pub struct Keychain;

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use core_foundation::data::CFData;
    use security_framework::{item::{ItemAddOptions, ItemAddValue, ItemClass, ItemSearchOptions}, os::macos::keychain::SecKeychain, passwords};
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn error(e: security_framework::base::Error) -> anyhow::Error {
        match e.code() {
            -25308 => anyhow!("the keychain is locked or needs permission"),
            _ => anyhow!("keychain error: {}", e),
        }
    }
    fn run<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
        let _guard = LOCK.lock().map_err(|_| anyhow!("keychain unavailable"))?;
        let _interaction = SecKeychain::disable_user_interaction().map_err(error)?;
        f()
    }
    impl Store for Keychain {
        fn get(&self, r: &Reference) -> Result<Option<Vec<u8>>> {
            run(|| match passwords::get_generic_password(&r.service(), "poo") {
                Ok(v) => Ok(Some(v)), Err(e) if e.code() == -25300 => Ok(None), Err(e) => Err(error(e))
            })
        }
        fn set(&self, r: &Reference, value: &[u8]) -> Result<()> {
            run(|| {
                let mut opts = ItemAddOptions::new(ItemAddValue::Data { class: ItemClass::generic_password(), data: CFData::from_buffer(value) });
                opts.set_service(r.service()).set_account_name("poo");
                opts.add().map_err(error)
            })
        }
        fn present(&self, r: &Reference) -> Result<bool> {
            run(|| {
                let mut opts = ItemSearchOptions::new();
                opts.class(ItemClass::generic_password()).service(&r.service()).account("poo").load_attributes(true);
                match opts.search() { Ok(v) => Ok(!v.is_empty()), Err(e) if e.code() == -25300 => Ok(false), Err(e) => Err(error(e)) }
            })
        }
    }
}
#[cfg(not(target_os = "macos"))]
impl Store for Keychain {
    fn get(&self, _: &Reference) -> Result<Option<Vec<u8>>> { bail!("secret storage needs the macOS keychain") }
    fn set(&self, _: &Reference, _: &[u8]) -> Result<()> { bail!("secret storage needs the macOS keychain") }
    fn present(&self, _: &Reference) -> Result<bool> { bail!("secret storage needs the macOS keychain") }
}

#[cfg(test)]
pub(crate) mod testsupport {
    use super::*;
    use std::{cell::RefCell, collections::HashMap};
    #[derive(Default)]
    pub struct Fake { pub items: RefCell<HashMap<String, Vec<u8>>>, pub locked: bool, pub writes: RefCell<usize> }
    impl Store for Fake {
        fn get(&self, r: &Reference) -> Result<Option<Vec<u8>>> { if self.locked { bail!("locked"); } Ok(self.items.borrow().get(&r.0).cloned()) }
        fn set(&self, r: &Reference, v: &[u8]) -> Result<()> { if self.locked { bail!("locked"); } let mut m = self.items.borrow_mut(); if m.contains_key(&r.0) { bail!("exists"); } m.insert(r.0.clone(), v.to_vec()); *self.writes.borrow_mut() += 1; Ok(()) }
        fn present(&self, r: &Reference) -> Result<bool> { Ok(self.get(r)?.is_some()) }
    }
}

#[cfg(test)]
mod secret_reference_tests {
    use super::*;
    #[test]
    fn secret_reference_parsing() {
        if crate::isolated_secret_test("secrets::secret_reference_tests::secret_reference_parsing") { return; }
        assert!(Reference::parse("keychain:app/prod.env_1-2").is_ok());
        for s in ["keychain:", "other:x", "keychain:x#id", "keychain:a b", "keychain:☃", &format!("keychain:{}", "x".repeat(201))] { assert!(Reference::parse(s).is_err()); }
    }
}
