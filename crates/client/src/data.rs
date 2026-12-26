//! The content of one device, which its app and the exchange with the service share.

use std::collections::BTreeSet;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use kybisis_core::ids::{OpId, VaultId};
use kybisis_core::replica::{EditError, Replica};
use kybisis_core::sync::Client;

use crate::http::{Error, random};
use crate::local::{Local, Touched};

/// The vault of a device that is not connected.
pub const NOWHERE: VaultId = VaultId([0; 16]);

/// The local copy, in memory and as stored.
#[derive(Debug)]
pub struct Data {
    pub client: Client,
    pub local: Local,
}

impl Data {
    pub fn save(&mut self, touched: &Touched) -> Result<(), Error> {
        self.local.save(&self.client, touched)
    }

    /// Makes several edits and stores them: all or none. `write` gets an operation ID for each.
    pub fn edit(
        &mut self,
        write: impl FnOnce(&mut Replica, &mut dyn FnMut() -> OpId) -> Result<(), EditError>,
    ) -> Result<(), Error> {
        let mut ops = Vec::new();
        let edited = write(&mut self.client.replica, &mut || {
            ops.push(OpId(random()));
            ops[ops.len() - 1]
        });
        let stored = edited
            .map_err(Error::from)
            .and_then(|()| self.save(&Touched::Keys(BTreeSet::new())));
        if stored.is_err() {
            // An edit that was reported as failed must not be saved with the next one.
            for op in ops.into_iter().rev() {
                self.client.replica.withdraw(op);
            }
        }
        stored
    }
}

/// Where the data is while the exchange waits for the network. An app can edit it there.
///
/// Nobody else may use it while the exchange computes something from it. That takes milliseconds,
/// while an answer can take half a minute.
#[derive(Default)]
pub struct Shared {
    slot: Mutex<Option<Data>>,
    returned: Condvar,
    /// Hears about the data whenever it comes back here.
    seen: Mutex<Option<Seen>>,
}

type Seen = Box<dyn FnMut(&Data) + Send>;

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Shared(..)")
    }
}

impl Shared {
    pub fn new(seen: impl FnMut(&Data) + Send + 'static) -> Shared {
        Shared {
            seen: Mutex::new(Some(Box::new(seen))),
            ..Shared::default()
        }
    }

    pub fn put(&self, data: Data) {
        let mut slot = self.slot.lock().expect("nobody panics holding it");
        self.tell(&data);
        *slot = Some(data);
        self.returned.notify_all();
    }

    fn tell(&self, data: &Data) {
        if let Some(seen) = &mut *self.seen.lock().expect("nobody panics holding it") {
            seen(data);
        }
    }

    /// The slot with the data in it. Waits until whoever has it is done.
    fn full(&self) -> MutexGuard<'_, Option<Data>> {
        let slot = self.slot.lock().expect("nobody panics holding it");
        let empty = |slot: &mut Option<Data>| slot.is_none();
        let full = self.returned.wait_while(slot, empty);
        full.expect("nobody panics holding it")
    }

    pub fn take(&self) -> Data {
        self.full().take().expect("it is full")
    }

    /// Uses the data where it is.
    pub fn with<T>(&self, run: impl FnOnce(&mut Data) -> T) -> T {
        let mut slot = self.full();
        let data = slot.as_mut().expect("it is full");
        let result = run(data);
        self.tell(data);
        result
    }
}

/// The data in the hands of a session. It has it except while it waits for the network.
#[derive(Debug)]
pub struct Held {
    data: Option<Data>,
    shared: Arc<Shared>,
}

impl Held {
    pub fn new(data: Data, shared: Arc<Shared>) -> Held {
        Held {
            data: Some(data),
            shared,
        }
    }

    pub fn lend(&mut self) {
        self.shared.put(self.data.take().expect("not lent already"));
    }

    pub fn take_back(&mut self) {
        self.data = Some(self.shared.take());
    }
}

impl Drop for Held {
    /// Leaves it to the app.
    fn drop(&mut self) {
        if let Some(data) = self.data.take() {
            // Nobody may be there any more. Then it goes away with `shared`.
            self.shared.put(data);
        }
    }
}

impl Deref for Held {
    type Target = Data;
    fn deref(&self) -> &Data {
        self.data.as_ref().expect("not lent")
    }
}

impl DerefMut for Held {
    fn deref_mut(&mut self) -> &mut Data {
        self.data.as_mut().expect("not lent")
    }
}
