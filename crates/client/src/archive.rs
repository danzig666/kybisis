//! Exporting a vault's content to an encrypted file, and importing such a file (plan, section 10).
//!
//! The file is in the age format, so the `age` program can also open it.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use age::secrecy::SecretString;
use age::{Decryptor, Encryptor, scrypt};
use kybisis_core::archive::{
    Archive, Header, MAX_FRAME, Reading, frames, passphrase, typed_passphrase,
};
use kybisis_core::hlc::TimeSource;
use kybisis_core::replica::{Change, RecordKey, View};

use crate::app::App;
use crate::data::Data;
use crate::history::{Why, become_like};
use crate::http::{Error, random};
use crate::session::Session;

/// The passphrase has 140 random bits, so making each guess slow adds nothing. This takes a
/// fraction of a second and 32 MiB, also on a small device.
const WORK: u8 = 15;
/// For a passphrase someone chose, `age` may have used more. This is a GiB.
const MAX_WORK: u8 = 20;

/// What an import would do, or did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Import {
    /// Records that are not here.
    pub added: Vec<RecordKey>,
    /// Records that are here with other values.
    pub different: Vec<RecordKey>,
    /// Records that were deleted here.
    pub deleted_here: Vec<RecordKey>,
    /// How many are the same in both.
    pub same: usize,
    /// How many the archive only knows as deleted. An import never deletes anything.
    pub deleted_there: usize,
    /// About how much the added records take.
    pub added_bytes: usize,
}

fn failed(error: &dyn std::fmt::Display) -> Error {
    Error::Local(error.to_string())
}

/// Reads an archive to its end. Nothing of it is used if any part is damaged.
pub fn read_archive(path: &Path, passphrase: &str) -> Result<Archive, Error> {
    let file = File::open(path).map_err(|e| failed(&format!("{}: {e}", path.display())))?;
    let secret = SecretString::from(typed_passphrase(passphrase));
    let mut identity = scrypt::Identity::new(secret);
    identity.set_max_work_factor(MAX_WORK);
    let mut content = Decryptor::new_buffered(BufReader::new(file))
        .and_then(|d| d.decrypt(std::iter::once(&identity as &dyn age::Identity)))
        .map_err(|e| match e {
            age::DecryptError::DecryptionFailed | age::DecryptError::NoMatchingKeys => {
                Error::Invalid("the passphrase does not open this file".to_owned())
            }
            other => Error::Invalid(other.to_string()),
        })?;
    let damaged = |_| Error::Damaged("the export");
    let mut reading = Reading::default();
    loop {
        let mut length = [0; 4];
        // Reading the last byte also proves that the file was not cut off.
        if content.read(&mut length[..1]).map_err(damaged)? == 0 {
            break;
        }
        content.read_exact(&mut length[1..]).map_err(damaged)?;
        let length = u32::from_be_bytes(length) as usize;
        if length > MAX_FRAME {
            return Err(Error::Damaged("the export"));
        }
        let mut frame = vec![0; length];
        content.read_exact(&mut frame).map_err(damaged)?;
        reading.accept(&frame)?;
    }
    Ok(reading.finish()?)
}

/// Writes `view` to a new file, and gives the passphrase for it.
fn write_new(path: &Path, header: &Header, view: &View) -> Result<String, Error> {
    if path.exists() {
        return Err(failed(&format!("{} exists already", path.display())));
    }
    let mut partial = path.as_os_str().to_owned();
    partial.push(".kybisis-partial");
    let partial = PathBuf::from(partial);
    let result = write_archive(&partial, header, view).and_then(|secret| {
        std::fs::rename(&partial, path).map_err(|e| failed(&e))?;
        Ok(secret)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

fn write_archive(path: &Path, header: &Header, view: &View) -> Result<String, Error> {
    let secret = passphrase(random());
    let mut recipient = scrypt::Recipient::new(SecretString::from(secret.clone()));
    recipient.set_work_factor(WORK);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|e| failed(&format!("{}: {e}", path.display())))?;
    let write = |file: File| -> std::io::Result<()> {
        let encryptor = Encryptor::with_recipients(std::iter::once(&recipient as _))
            .map_err(std::io::Error::other)?;
        let mut out = encryptor.wrap_output(BufWriter::new(file))?;
        for frame in frames(header, view).map_err(|e| std::io::Error::other(e.to_string()))? {
            out.write_all(&(frame.len() as u32).to_be_bytes())?;
            out.write_all(&frame)?;
        }
        let file = out.finish()?.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()
    };
    write(file).map_err(|e| failed(&e))?;
    // Reads it back before anyone relies on it.
    let archive = read_archive(path, &secret)?;
    if archive.header != *header || archive.records != view.records {
        return Err(Error::Damaged("the export"));
    }
    Ok(secret)
}

impl Data {
    /// What an export contains.
    fn exported(&self) -> View {
        View {
            records: self.client.replica.view(),
            // Writes from a clock that is far ahead are not visible yet. In a file without a clock
            // they would replace what the user sees now.
            held: Vec::new(),
        }
    }

    fn preview(&self, app: &str, archive: &Archive) -> Result<Import, Error> {
        if archive.header.app != app {
            return Err(Error::Invalid(format!(
                "the export is from {:?}, and this is {app:?}",
                archive.header.app
            )));
        }
        let mut import = Import::default();
        for (key, state) in &archive.records {
            let Some(there) = state.values() else {
                import.deleted_there += 1;
                continue;
            };
            match self.client.replica.get(key) {
                None => {
                    import.added.push(key.clone());
                    import.added_bytes += Change {
                        key: key.clone(),
                        state: state.clone(),
                    }
                    .size();
                }
                Some(here) => match here.values() {
                    None => import.deleted_here.push(key.clone()),
                    Some(here) if here == there => import.same += 1,
                    Some(_) => import.different.push(key.clone()),
                },
            }
        }
        Ok(import)
    }

    fn import(
        &mut self,
        app: &str,
        archive: &Archive,
        overwrite: bool,
        time: TimeSource,
    ) -> Result<Import, Error> {
        let import = self.preview(app, archive)?;
        let mut keys: Vec<_> = import.added.iter().collect();
        if overwrite {
            keys.extend(import.different.iter().chain(&import.deleted_here));
        }
        if keys.is_empty() {
            return Ok(import);
        }
        self.local.mark(Some(Why::Import));
        let edited = self.edit(|replica, op| {
            keys.into_iter().try_for_each(|key| {
                let there = archive.records[key].values().unwrap_or_default();
                become_like(replica, key, Some(there), op, time)
            })
        });
        self.local.mark(None);
        edited.map(|()| import)
    }
}

impl Session {
    /// Writes everything the application sees, also what was not sent yet, to a new file. Returns the
    /// passphrase, which is kept nowhere.
    pub fn export(&self, path: &Path) -> Result<String, Error> {
        let header = Header {
            app: self.identity.app.clone(),
            vault: self.place.vault,
            generation: self.place.generation,
            created_ms: self.http.time().wall_ms,
        };
        write_new(path, &header, &self.data.exported())
    }

    /// Compares an archive with what is here.
    pub fn preview(&self, archive: &Archive) -> Result<Import, Error> {
        self.data.preview(&self.identity.app, archive)
    }

    /// Adds the records that are missing here, as new edits by this device. With `overwrite`, those
    /// that differ or were deleted here also get the archive's values. All of it is saved, or
    /// nothing. Doing it again changes nothing.
    pub fn import(&mut self, archive: &Archive, overwrite: bool) -> Result<Import, Error> {
        let time = self.http.time();
        self.data
            .import(&self.identity.app, archive, overwrite, time)
    }
}

impl App {
    /// Writes everything the app shows to a new encrypted file. Returns the passphrase, which is kept
    /// nowhere: show it once. It needs no network and no other device. A large vault takes a moment.
    pub fn export(&self, path: &Path) -> Result<String, Error> {
        let (vault, generation) = self.inner.origin_of_exports();
        let header = Header {
            app: self.inner.options.app.clone(),
            vault,
            generation,
            created_ms: self.inner.time().wall_ms,
        };
        let view = self.inner.shared.with(|data| data.exported())?;
        write_new(path, &header, &view)
    }

    /// What importing a file would do, see [`read_archive`]. Nothing is changed yet.
    pub fn preview_import(&self, archive: &Archive) -> Result<Import, Error> {
        let app = &self.inner.options.app;
        self.inner.shared.with(|data| data.preview(app, archive))?
    }

    /// Adds the records that are missing here. With `overwrite`, those that differ or were deleted
    /// here also get the file's values. All of it is stored or nothing, and doing it again changes
    /// nothing. Like any edit it reaches the other devices, and it makes a restore point first.
    pub fn import(&self, archive: &Archive, overwrite: bool) -> Result<Import, Error> {
        let app = &self.inner.options.app;
        let time = self.inner.time();
        let import = self
            .inner
            .shared
            .with(|data| data.import(app, archive, overwrite, time))??;
        self.inner.interrupt.interrupt();
        Ok(import)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use kybisis_core::cbor::Value;

    use super::*;

    /// Written by the age format's own JavaScript library. `export.json` has the passphrase and the
    /// content.
    #[test]
    fn a_file_from_another_implementation_opens() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/fixtures");
        let about = std::fs::read_to_string(fixtures.join("export.json")).unwrap();
        let (_, rest) = about.split_once("\"passphrase\": \"").unwrap();
        let (passphrase, _) = rest.split_once('"').unwrap();
        let archive = read_archive(&fixtures.join("export.age"), passphrase).unwrap();
        assert_eq!(archive.header.app, "org.example.notes");
        assert_eq!(archive.header.generation, 2);
        let values = |id| archive.records[&RecordKey::new("notes", id)].values();
        let hello = BTreeMap::from([("text".to_owned(), Value::text("hello"))]);
        assert_eq!(values("kept"), Some(hello));
        assert_eq!(values("deleted"), None);
    }
}
