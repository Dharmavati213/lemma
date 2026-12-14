//! Per-document asynchronous coalesced saving and file decoding.

use crate::document::{DocRef, Document};
use crate::hooks::{HookId, Hooks};
use gio::prelude::*;
use lemma_core::fnv1a64;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

type SavedHook = dyn Fn(&Path, &str);

thread_local! {
    static SAVED: Hooks<SavedHook> = Hooks::default();
    static SAVING: Hooks<dyn Fn(&Document)> = Hooks::default();
}

pub fn connect_saved(f: impl Fn(&Path, &str) + 'static) -> HookId {
    SAVED.with(|h| h.add(Rc::new(f)))
}
pub fn disconnect_saved(id: HookId) {
    SAVED.with(|h| h.remove(id));
}
pub fn connect_saving(f: impl Fn(&Document) + 'static) -> HookId {
    SAVING.with(|h| h.add(Rc::new(f)))
}
pub fn disconnect_saving(id: HookId) {
    SAVING.with(|h| h.remove(id));
}

pub const FALLBACK_CHARSET: &str = "ISO-8859-15";
const DISK_ATTRIBUTES: &str = "etag::value,standard::size";
const REPLACE_PATIENCE: Duration = Duration::from_secs(1);
const REPLACE_PAUSE: Duration = Duration::from_millis(40);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveError {
    ExternallyModified,
    Io(String),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExternallyModified => f.write_str("the file was changed by another program"),
            Self::Io(msg) => f.write_str(msg),
        }
    }
}
impl std::error::Error for SaveError {}

impl From<glib::Error> for SaveError {
    fn from(e: glib::Error) -> Self {
        let ext = e.matches(sourceview5::FileSaverError::ExternallyModified)
            || e.matches(gio::IOErrorEnum::WrongEtag);
        if ext {
            Self::ExternallyModified
        } else {
            Self::Io(e.message().to_owned())
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum DiskState {
    #[default]
    Unknown,
    Absent,
    Present {
        etag: Option<String>,
        size: u64,
        hash: u64,
    },
}

impl DiskState {
    pub(crate) fn of(bytes: &[u8], etag: Option<glib::GString>) -> Self {
        Self::Present {
            etag: etag.map(String::from),
            size: bytes.len() as u64,
            hash: fnv1a64(&[bytes]),
        }
    }
}

pub(crate) struct Decoded {
    pub text: String,
    pub charset: Option<String>,
}

pub(crate) fn decode(bytes: &[u8], charset: Option<&str>) -> Result<Decoded, String> {
    let conv = |from: &str| -> Result<String, String> {
        let (out, _) = glib::convert(bytes, "UTF-8", from)
            .map_err(|e| format!("it cannot be read as {from}: {e}"))?;
        String::from_utf8(out.to_vec()).map_err(|_| format!("it cannot be read as {from}"))
    };
    let decoded = match charset {
        Some(cs) => Decoded {
            text: conv(cs)?,
            charset: Some(cs.to_owned()),
        },
        None => match std::str::from_utf8(bytes) {
            Ok(t) => Decoded {
                text: t.to_owned(),
                charset: None,
            },
            Err(_) => Decoded {
                text: conv(FALLBACK_CHARSET)?,
                charset: Some(FALLBACK_CHARSET.into()),
            },
        },
    };
    if decoded.text.contains('\0') {
        return Err("it contains NUL characters (is it a binary file?)".into());
    }
    Ok(decoded)
}

pub(crate) fn encoded_hash(text: &str, charset: Option<&str>) -> Option<u64> {
    match charset {
        None => Some(fnv1a64(&[text.as_bytes()])),
        Some(cs) => glib::convert(text.as_bytes(), cs, "UTF-8")
            .ok()
            .map(|(b, _)| fnv1a64(&[&b[..]])),
    }
}

pub fn unwritable(text: &str, charset: &str) -> Vec<char> {
    let mut tried = std::collections::HashSet::new();
    let cant =
        |c: &char| glib::convert(c.encode_utf8(&mut [0; 4]).as_bytes(), charset, "UTF-8").is_err();
    text.chars()
        .filter(|c| !c.is_ascii() && tried.insert(*c))
        .filter(cant)
        .collect()
}

pub fn quoted_chars(chars: &[char]) -> String {
    let shown: Vec<String> = chars.iter().take(5).map(|c| format!("“{c}”")).collect();
    match (shown.as_slice(), chars.len()) {
        (_, n) if n > 5 => format!("{} and more", shown.join(", ")),
        ([one], _) => one.clone(),
        ([rest @ .., last], _) => format!("{} and {last}", rest.join(", ")),
        ([], _) => String::new(),
    }
}

type Waiter = async_channel::Sender<Result<(), SaveError>>;

#[derive(Default)]
struct State {
    requested: u64,
    completed: u64,
    running: bool,
    overwrite: bool,
    waiters: Vec<(u64, Waiter)>,
}

#[derive(Default)]
pub struct Saver {
    state: RefCell<State>,
    own_writes: Cell<(Option<u64>, Option<u64>)>, // (latest, running)
    charset: RefCell<Option<String>>,
    disk: RefCell<DiskState>,
}

impl Saver {
    pub(crate) fn new() -> Self {
        Self::default()
    }
    pub fn charset(&self) -> Option<String> {
        self.charset.borrow().clone()
    }
    pub(crate) fn write_as_utf8(&self) {
        self.charset.replace(None);
    }

    pub fn is_own_write(&self, hash: u64) -> bool {
        let (latest, running) = self.own_writes.get();
        running == Some(hash) || latest == Some(hash)
    }

    pub(crate) fn disk_hash(&self) -> Option<u64> {
        match &*self.disk.borrow() {
            DiskState::Present { hash, .. } => Some(*hash),
            _ => None,
        }
    }

    pub(crate) fn set_loaded(&self, charset: Option<String>, disk: DiskState) {
        self.charset.replace(charset);
        self.disk.replace(disk);
        self.own_writes.set((None, self.own_writes.get().1));
    }

    pub(crate) fn request(
        &self,
        doc: &DocRef,
        overwrite: bool,
    ) -> impl Future<Output = Result<(), SaveError>> + use<> {
        let (tx, rx) = async_channel::bounded(1);
        let start = {
            let mut st = self.state.borrow_mut();
            st.requested += 1;
            let ticket = st.requested;
            st.overwrite |= overwrite;
            st.waiters.push((ticket, tx));
            !std::mem::replace(&mut st.running, true)
        };
        if start {
            glib::spawn_future_local(run(Rc::downgrade(doc)));
        }
        async move {
            let closed = || {
                Err(SaveError::Io(
                    "the document was closed before it was saved".into(),
                ))
            };
            rx.recv().await.unwrap_or_else(|_| closed())
        }
    }

    fn encode(&self, text: &str) -> Result<Vec<u8>, SaveError> {
        let cs = self.charset.borrow();
        let Some(cs) = cs.as_deref() else {
            return Ok(text.as_bytes().to_vec());
        };
        glib::convert(text.as_bytes(), cs, "UTF-8")
            .map(|(b, _)| b.to_vec())
            .map_err(|e| {
                let msg = match unwritable(text, cs).as_slice() {
                    [] => format!("the text cannot be written in the file's encoding, {cs}: {e}"),
                    c => format!("the file's encoding, {cs}, cannot hold {}", quoted_chars(c)),
                };
                SaveError::Io(msg)
            })
    }

    async fn check_disk(&self, file: &gio::File) -> Result<Option<String>, SaveError> {
        let (etag, size, hash) = match self.disk.borrow().clone() {
            DiskState::Unknown => return Ok(None),
            DiskState::Absent => (None, None, None),
            DiskState::Present { etag, size, hash } => (etag, Some(size), Some(hash)),
        };
        let info = match file
            .query_info_future(
                DISK_ATTRIBUTES,
                gio::FileQueryInfoFlags::NONE,
                glib::Priority::DEFAULT,
            )
            .await
        {
            Ok(i) => i,
            Err(e) if e.matches(gio::IOErrorEnum::NotFound) => return Ok(None),
            Err(e) => return Err(SaveError::Io(e.message().to_owned())),
        };
        let cur = info.etag().map(String::from);
        if cur.is_some() && cur == etag && u64::try_from(info.size()).ok() == size {
            return Ok(cur);
        }
        let hash = hash.ok_or(SaveError::ExternallyModified)?;
        let loaded = match file.path() {
            Some(p) => crate::workspace::load_file(&p).await,
            None => file.load_contents_future().await,
        };
        let (bytes, etag) = loaded.map_err(|e| SaveError::Io(e.message().to_owned()))?;
        if fnv1a64(&[&bytes]) == hash {
            Ok(etag.map(String::from))
        } else {
            Err(SaveError::ExternallyModified)
        }
    }
}

async fn run(doc: Weak<Document>) {
    loop {
        let Some(doc) = doc.upgrade() else { return };
        let (ticket, overwrite) = {
            let mut st = doc.saver.state.borrow_mut();
            if st.completed >= st.requested {
                st.running = false;
                return;
            }
            (st.requested, std::mem::take(&mut st.overwrite))
        };
        let res = write(&doc, overwrite).await;
        if let Err(e) = &res {
            tracing::warn!("saving {} failed: {e}", doc.path().display());
        }
        let ready: Vec<Waiter> = {
            let mut st = doc.saver.state.borrow_mut();
            st.completed = ticket;
            let (done, wait): (Vec<_>, Vec<_>) =
                st.waiters.drain(..).partition(|(t, _)| *t <= ticket);
            st.waiters = wait;
            done.into_iter().map(|(_, tx)| tx).collect()
        };
        for tx in ready {
            let _ = tx.try_send(res.clone());
        }
    }
}

async fn write(doc: &Document, overwrite: bool) -> Result<(), SaveError> {
    let (saver, version) = (&doc.saver, doc.version());
    for f in SAVING.with(Hooks::snapshot) {
        f(doc);
    }
    let obs = SAVED.with(|h| !h.is_empty());
    let (bytes, text) =
        doc.with_text(|t| saver.encode(t).map(|b| (b, obs.then(|| t.to_owned()))))?;
    let etag = if overwrite {
        None
    } else {
        saver.check_disk(&gio::File::for_path(doc.path())).await?
    };
    let (hash, size) = (fnv1a64(&[&bytes]), bytes.len() as u64);
    saver.own_writes.set((saver.own_writes.get().0, Some(hash)));
    let written = replace_file(doc.path(), bytes, etag).await;
    let latest = if written.is_ok() {
        Some(hash)
    } else {
        saver.own_writes.get().0
    };
    saver.own_writes.set((latest, None));
    let etag = written?;
    saver.disk.replace(DiskState::Present {
        etag: etag.map(String::from),
        size,
        hash,
    });
    doc.mark_saved(version);
    if let Some(text) = text {
        for f in SAVED.with(Hooks::snapshot) {
            f(doc.path(), &text);
        }
    }
    Ok(())
}

async fn replace_file(
    path: &Path,
    bytes: Vec<u8>,
    etag: Option<String>,
) -> Result<Option<glib::GString>, SaveError> {
    let (bytes, started) = (Arc::new(bytes), Instant::now());
    loop {
        let (p, b, et) = (path.to_path_buf(), bytes.clone(), etag.clone());
        let res = gio::spawn_blocking(move || {
            let f = gio::File::for_path(p);
            f.replace_contents(
                &b,
                et.as_deref(),
                false,
                gio::FileCreateFlags::NONE,
                gio::Cancellable::NONE,
            )
        })
        .await
        .map_err(|_| SaveError::Io("the write did not finish".into()))?;
        match res {
            Ok(et) => return Ok(et),
            Err(e)
                if cfg!(windows)
                    && e.matches(gio::IOErrorEnum::PermissionDenied)
                    && started.elapsed() < REPLACE_PATIENCE =>
            {
                glib::timeout_future(REPLACE_PAUSE).await;
            }
            Err(e) => return Err(SaveError::from(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charset_encoding_and_unwritable_reporting() {
        let s = Saver::new();
        s.set_loaded(Some(FALLBACK_CHARSET.into()), DiskState::Unknown);
        assert_eq!(s.encode("café, 50 €\n").unwrap(), b"caf\xe9, 50 \xa4\n");
        let e1 = "the file's encoding, ISO-8859-15, cannot hold “→”, “’” and “ő”";
        let e2 = "the file's encoding, ISO-8859-15, cannot hold “α”, “β”, “γ”, “δ”, “ε” and more";
        assert_eq!(
            s.encode("a → b, d’Erdős → c\n"),
            Err(SaveError::Io(e1.into()))
        );
        assert_eq!(s.encode("αβγδεζη"), Err(SaveError::Io(e2.into())));
        assert_eq!(unwritable("Gödel, Ångström, 50 €", FALLBACK_CHARSET), []);
        assert_eq!(unwritable("x ’ y ’ z –", FALLBACK_CHARSET), ['’', '–']);
        assert_eq!(unwritable("anything → ő", "UTF-8"), []);
        assert_eq!(
            (quoted_chars(&['’']), Saver::new().encode("→\n").unwrap()),
            ("“’”".into(), "→\n".into())
        );
        assert_eq!(
            encoded_hash("café", None),
            Some(fnv1a64(&["café".as_bytes()]))
        );
        assert_eq!(
            encoded_hash("café", Some(FALLBACK_CHARSET)),
            Some(fnv1a64(&[b"caf\xe9"]))
        );
        assert_eq!(encoded_hash("a → b", Some(FALLBACK_CHARSET)), None);
    }
}
