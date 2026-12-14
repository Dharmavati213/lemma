//! Anthropic API key storage and lookup: env var, GNOME keyring, macOS Keychain, or Windows Credential Manager.

use lemma_core::process::{command, find_in_path, is_executable, run_with_timeout};
use std::{ffi::OsStr, fmt, io, path::PathBuf, process::ExitStatus, time::Duration};

pub const ENV_VAR: &str = "ANTHROPIC_API_KEY";
const LABEL: &str = "Lemma Anthropic API key";
const ATTRS: [&str; 4] = ["service", "lemma", "kind", "anthropic-api-key"];
const KEYCHAIN: [&str; 4] = ["-s", "lemma", "-a", "anthropic-api-key"];
const TIMEOUT: Duration = Duration::from_secs(120);

pub const KEYRING_DESCRIPTION: &str = if cfg!(target_os = "macos") {
    "the macOS Keychain"
} else if cfg!(windows) {
    "the Windows Credential Manager"
} else {
    "the GNOME keyring (secret-tool)"
};

#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(String);

impl ApiKey {
    pub fn new(key: &str) -> Option<Self> {
        let k = key.trim();
        let bad = k.is_empty()
            || k.len() > 4096
            || k.chars().any(|c| c.is_control() || c.is_whitespace());
        (!bad).then(|| Self(k.to_owned()))
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
    pub fn redact(&self, text: &str) -> String {
        text.replace(self.0.as_str(), "<redacted>")
    }
}
impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}
impl fmt::Display for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySource {
    Env,
    Keyring,
}
impl KeySource {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Env => "from ANTHROPIC_API_KEY",
            Self::Keyring if cfg!(target_os = "macos") => "from macOS Keychain",
            Self::Keyring if cfg!(windows) => "from Windows Credential Manager",
            Self::Keyring => "from GNOME keyring",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Protocol {
    SecretTool,
    MacSecurity,
    WindowsCredentials,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keyring {
    program: PathBuf,
    protocol: Protocol,
}
impl Default for Keyring {
    fn default() -> Self {
        if cfg!(target_os = "macos") {
            Self::macos_keychain("/usr/bin/security")
        } else if cfg!(windows) {
            Self::windows_credentials("lemma/anthropic-api-key")
        } else {
            Self::with_program("secret-tool")
        }
    }
}

fn fail(what: &str, err: &str) -> io::Error {
    io::Error::other(format!("{what} failed: {}", err.trim()))
}

impl Keyring {
    pub fn with_program(p: impl Into<PathBuf>) -> Self {
        Self {
            program: p.into(),
            protocol: Protocol::SecretTool,
        }
    }
    pub fn macos_keychain(p: impl Into<PathBuf>) -> Self {
        Self {
            program: p.into(),
            protocol: Protocol::MacSecurity,
        }
    }
    pub fn windows_credentials(t: &str) -> Self {
        Self {
            program: PathBuf::from(t),
            protocol: Protocol::WindowsCredentials,
        }
    }
    pub fn on_path(path: &OsStr) -> Option<Self> {
        std::env::split_paths(path)
            .map(|d| d.join("secret-tool"))
            .find(|p| is_executable(p))
            .map(Self::with_program)
    }
    pub fn available(&self) -> bool {
        self.protocol == Protocol::WindowsCredentials
            || find_in_path(self.program.as_os_str()).is_some()
    }

    pub fn lookup(&self) -> io::Result<Option<ApiKey>> {
        match self.protocol {
            Protocol::WindowsCredentials => credentials::read(&self.program.to_string_lossy()),
            Protocol::MacSecurity => {
                let (st, out, err) =
                    self.run(&["find-generic-password"], &KEYCHAIN, &["-w"], None)?;
                ret_if!(st.success() => Ok(ApiKey::new(&out)));
                ret_if!(st.code() == Some(44) => Ok(None));
                Err(fail("security find-generic-password", &err))
            }
            Protocol::SecretTool => {
                let (st, out, err) = self.run(&["lookup"], &ATTRS, &[], None)?;
                ret_if!(st.success() => Ok(ApiKey::new(&out)));
                ret_if!(err.trim().is_empty() => Ok(None));
                Err(fail("secret-tool lookup", &err))
            }
        }
    }

    pub fn store(&self, key: &ApiKey) -> io::Result<()> {
        match self.protocol {
            Protocol::WindowsCredentials => {
                credentials::write(&self.program.to_string_lossy(), key)
            }
            Protocol::MacSecurity => {
                let bad = io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "key contains quote or backslash",
                );
                ret_if!(key.expose().contains(['"', '\\']) => Err(bad));
                let [s, svc, a, acc] = KEYCHAIN;
                let cmd = format!(
                    "add-generic-password -U {s} {svc} {a} {acc} -l \"{LABEL}\" -w \"{}\"\n",
                    key.expose()
                );
                let (_, _, err) = self.run(&["-i"], &[], &[], Some(&cmd))?;
                ret_if!(self.lookup()?.as_ref() == Some(key) => Ok(()));
                Err(fail("security add-generic-password", &key.redact(&err)))
            }
            Protocol::SecretTool => {
                let label = format!("--label={LABEL}");
                let (st, _, err) = self.run(&["store", &label], &ATTRS, &[], Some(key.expose()))?;
                ret_if!(st.success() => Ok(()));
                Err(fail("secret-tool store", &key.redact(&err)))
            }
        }
    }

    pub fn clear(&self) -> io::Result<()> {
        match self.protocol {
            Protocol::WindowsCredentials => credentials::delete(&self.program.to_string_lossy()),
            Protocol::MacSecurity => {
                let (st, _, err) = self.run(&["delete-generic-password"], &KEYCHAIN, &[], None)?;
                ret_if!(st.success() || st.code() == Some(44) => Ok(()));
                Err(fail("security delete-generic-password", &err))
            }
            Protocol::SecretTool => {
                let (st, _, err) = self.run(&["clear"], &ATTRS, &[], None)?;
                ret_if!(st.success() || err.trim().is_empty() => Ok(()));
                Err(fail("secret-tool clear", &err))
            }
        }
    }

    fn run(
        &self,
        h: &[&str],
        m: &[&str],
        t: &[&str],
        stdin: Option<&str>,
    ) -> io::Result<(ExitStatus, String, String)> {
        let mut cmd = command(&self.program);
        cmd.args(h).args(m).args(t);
        let out =
            run_with_timeout(&mut cmd, stdin.map(str::as_bytes), TIMEOUT, None).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("cannot run {}: {e}", self.program.display()),
                )
            })?;
        let status = some_or!(out.status => {
            let n = self.program.file_name().unwrap_or(self.program.as_os_str()).to_string_lossy();
            Err(io::Error::new(io::ErrorKind::TimedOut, format!("{n} did not answer in time")))
        });
        Ok((
            status,
            String::from_utf8_lossy(&out.stdout).into(),
            String::from_utf8_lossy(&out.stderr).into(),
        ))
    }
}

#[cfg(not(windows))]
mod credentials {
    use super::ApiKey;
    use std::io;
    fn unsup() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows Credential Manager is Windows-only",
        )
    }
    pub(super) fn read(_: &str) -> io::Result<Option<ApiKey>> {
        Err(unsup())
    }
    pub(super) fn write(_: &str, _: &ApiKey) -> io::Result<()> {
        Err(unsup())
    }
    pub(super) fn delete(_: &str) -> io::Result<()> {
        Err(unsup())
    }
}

#[cfg(windows)]
mod credentials {
    use super::{ApiKey, LABEL};
    use std::io;
    use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
        CredReadW, CredWriteW,
    };
    fn wide(t: &str) -> Vec<u16> {
        t.encode_utf16().chain([0]).collect()
    }
    fn os_err(what: &str) -> io::Error {
        let e = io::Error::last_os_error();
        io::Error::new(
            e.kind(),
            format!("the Credential Manager could not {what}: {e}"),
        )
    }
    pub(super) fn read(target: &str) -> io::Result<Option<ApiKey>> {
        let (target, mut cred) = (wide(target), std::ptr::null_mut::<CREDENTIALW>());
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &raw mut cred) } == 0 {
            let e = io::Error::last_os_error();
            ret_if!(e.raw_os_error() == Some(ERROR_NOT_FOUND as i32) => Ok(None));
            return Err(os_err("be read"));
        }
        let key = unsafe {
            let blob = std::slice::from_raw_parts(
                (*cred).CredentialBlob,
                (*cred).CredentialBlobSize as usize,
            );
            let k = String::from_utf8(blob.to_vec()).ok();
            CredFree(cred.cast());
            k
        };
        Ok(key.as_deref().and_then(ApiKey::new))
    }
    pub(super) fn write(target: &str, key: &ApiKey) -> io::Result<()> {
        let (mut target, mut comment, mut user) =
            (wide(target), wide(LABEL), wide("anthropic-api-key"));
        let mut blob = key.expose().as_bytes().to_vec();
        let mut cred: CREDENTIALW = unsafe { std::mem::zeroed() };
        cred.Type = CRED_TYPE_GENERIC;
        cred.TargetName = target.as_mut_ptr();
        cred.Comment = comment.as_mut_ptr();
        cred.UserName = user.as_mut_ptr();
        cred.CredentialBlob = blob.as_mut_ptr();
        cred.CredentialBlobSize = u32::try_from(blob.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the key is too long"))?;
        cred.Persist = CRED_PERSIST_LOCAL_MACHINE;
        let ok = unsafe { CredWriteW(&raw const cred, 0) } != 0;
        blob.fill(0);
        ret_if!(ok => Ok(()));
        Err(os_err("store the key"))
    }
    pub(super) fn delete(target: &str) -> io::Result<()> {
        let target = wide(target);
        let ok = unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0
            || io::Error::last_os_error().raw_os_error() == Some(ERROR_NOT_FOUND as i32);
        ret_if!(ok => Ok(()));
        Err(os_err("remove the key"))
    }
}

pub fn lookup_with(env_value: Option<&OsStr>, keyring: &Keyring) -> Option<(ApiKey, KeySource)> {
    if let Some(k) = env_value.and_then(OsStr::to_str).and_then(ApiKey::new) {
        return Some((k, KeySource::Env));
    }
    match keyring.lookup() {
        Ok(k) => k.map(|k| (k, KeySource::Keyring)),
        Err(e) => {
            tracing::warn!("keys: the keyring could not be asked: {e}");
            None
        }
    }
}
pub fn lookup() -> Option<(ApiKey, KeySource)> {
    lookup_with(std::env::var_os(ENV_VAR).as_deref(), &Keyring::default())
}
pub fn store(key: &ApiKey) -> io::Result<()> {
    Keyring::default().store(key)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    fn the_credential_manager_stores_reads_and_removes_a_key() {
        let kr = Keyring::windows_credentials(&format!("lemma-test/{}", std::process::id()));
        assert!(kr.available());
        kr.clear().unwrap();
        assert_eq!(kr.lookup().unwrap(), None);
        for raw in ["sk-ant-test-0123456789", "sk-ant-test-replaced"] {
            let key = ApiKey::new(raw).unwrap();
            kr.store(&key).unwrap();
            assert_eq!(kr.lookup().unwrap(), Some(key));
        }
        kr.clear().unwrap();
        assert_eq!(kr.lookup().unwrap(), None);
        kr.clear().unwrap();
    }
}
