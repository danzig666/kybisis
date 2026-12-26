//! Random exchanges between a few devices and the simulator's model of the service. Another
//! implementation of the client gets the same edits and answers, and has to ask for the same things
//! and arrive at the same state each time.

use std::collections::{BTreeMap, BTreeSet};

use kybisis_core::cbor::{self, Value};
use kybisis_core::hlc::{EARLIEST_PLAUSIBLE_MS, MAX_HLC_DRIFT_MS, TimeSource};
use kybisis_core::ids::{OpId, ReplicaId, SnapshotId, VaultId};
use kybisis_core::replica::{Change, RecordKey, Replica};
use kybisis_core::sync::{
    Budget, Client, Closure, Cursor, PAGE, Reply, Request, Response, Status, StoredDownload,
};
use kybisis_core::wire::encode_changes;
use kybisis_sim::rng::Rng;
use kybisis_sim::server::{Message, PER_PAGE, Plan, Roster, Server};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};

use crate::hex;
use crate::histories::{FIELDS, KEYS, digest, edit, fields, time};

const DEVICES: usize = 3;

fn list(changes: &[Change]) -> Value {
    Value::Array(
        changes
            .iter()
            .map(|c| c.to_value().expect("small"))
            .collect(),
    )
}

fn optional(id: Option<[u8; 16]>) -> Value {
    id.map_or(Value::Null, Value::bytes)
}

fn short(value: &Value) -> String {
    hex(&Sha256::digest(cbor::encode(value).expect("small"))[..6])
}

/// Everything about a client that its replica does not cover.
fn small(client: &Client) -> String {
    let download = client.download().map_or(Value::Null, |d| {
        let pages = d.pages.map_or(Value::Null, |pages| {
            Value::Array(
                pages
                    .iter()
                    .map(|p| p.as_deref().map_or(Value::Null, list))
                    .collect(),
            )
        });
        Value::Array(vec![
            Value::bytes(d.snapshot.0),
            optional(d.through.map(|c| c.0)),
            pages,
        ])
    });
    short(&Value::Array(vec![client.small_state(), download]))
}

fn request_value(request: &Request) -> (&'static str, Value) {
    let (name, rest) = match request {
        Request::Read { vault, after } => (
            "read",
            vec![Value::bytes(vault.0), optional(after.map(|c| c.0))],
        ),
        Request::Append {
            vault,
            after,
            batch,
        } => (
            "append",
            vec![
                Value::bytes(vault.0),
                Value::bytes(after.0),
                Value::bytes(batch.op_id.0),
                list(&batch.changes),
            ],
        ),
        Request::Pin { vault, snapshot } => {
            ("pin", vec![Value::bytes(vault.0), Value::bytes(snapshot.0)])
        }
        Request::Page {
            vault,
            snapshot,
            page,
        } => (
            "page",
            vec![
                Value::bytes(vault.0),
                Value::bytes(snapshot.0),
                Value::Int(i64::from(*page)),
            ],
        ),
        Request::Publish {
            vault,
            previous,
            snapshot,
            through,
            pages,
        } => (
            "publish",
            vec![
                Value::bytes(vault.0),
                Value::bytes(previous.0),
                Value::bytes(snapshot.0),
                Value::bytes(through.0),
                Value::Array(pages.iter().map(|p| list(p)).collect()),
            ],
        ),
    };
    let mut all = vec![Value::text(name)];
    all.extend(rest);
    (name, Value::Array(all))
}

fn reply_value(reply: &Reply) -> (&'static str, Value) {
    let (name, rest) = match reply {
        Reply::Changes { changes, receipt } => {
            let entries = changes.entries.iter().map(|e| {
                Value::Array(vec![
                    Value::bytes(e.cursor.0),
                    Value::bytes(e.batch.op_id.0),
                    list(&e.batch.changes),
                ])
            });
            let rest = vec![
                Value::Array(entries.collect()),
                Value::bytes(changes.through.0),
                Value::bytes(changes.head.0),
                Value::bytes(changes.snapshot.0),
                Value::Bool(changes.read_only),
                optional(receipt.map(|op| op.0)),
            ];
            ("changes", rest)
        }
        Reply::FullRequired { snapshot } => ("full required", vec![Value::bytes(snapshot.0)]),
        Reply::Manifest { through, pages } => (
            "manifest",
            vec![Value::bytes(through.0), Value::Int(i64::from(*pages))],
        ),
        Reply::Page { changes } => ("page", vec![list(changes)]),
        Reply::Published => ("published", vec![]),
        Reply::Conflict => ("conflict", vec![]),
        Reply::CompactionRequired => ("compaction required", vec![]),
        Reply::SnapshotGone => ("snapshot gone", vec![]),
        Reply::ReadOnly => ("read only", vec![]),
        Reply::NoSpace => ("no space", vec![]),
        Reply::Closed(Closure::Successor(id)) => ("closed", vec![Value::bytes(id.0)]),
        Reply::Closed(Closure::Revoked | Closure::Shutdown) => ("closed", vec![Value::Null]),
        Reply::Unknown => ("unknown", vec![]),
    };
    let mut all = vec![Value::text(name)];
    all.extend(rest);
    (name, Value::Array(all))
}

/// Random identifiers, and the list of those that were used.
struct Ids {
    count: u64,
    used: Vec<[u8; 16]>,
}

impl Ids {
    fn next(&mut self) -> [u8; 16] {
        self.count += 1;
        let digest: [u8; 32] = Sha256::digest(self.count.to_be_bytes()).into();
        let id = digest[..16].try_into().expect("16 bytes");
        self.used.push(id);
        id
    }
}

struct Flight {
    request: Request,
    /// Once the service has handled it.
    response: Option<Response>,
}

struct World {
    rng: Rng,
    ids: Ids,
    large: bool,
    /// Whether answers come that no service gives.
    odd: bool,
    /// Whether nobody makes room before the log is full.
    lazy: bool,
    now: u64,
    clients: Vec<Client>,
    flights: Vec<Option<Flight>>,
    /// Requests that the network delivers again later.
    copies: Vec<(usize, Request)>,
    server: Server,
    backup: Server,
    /// The newest generation.
    vault: VaultId,
    seen: BTreeSet<String>,
}

impl World {
    fn pick(&mut self, n: usize) -> usize {
        self.rng.below(n as u64) as usize
    }

    fn time(&mut self) -> TimeSource {
        let mistake = [0, 0, 0, 2 * MAX_HLC_DRIFT_MS][self.pick(4)];
        time(&mut self.rng, self.now, mistake)
    }

    /// The service handles a request. What its checks refuse is lost.
    fn serve(&mut self, r: usize, message: &Message) -> Option<Response> {
        let tag = self.ids.next()[..8].try_into().expect("8 bytes");
        self.server.handle(r, message, self.now, tag).ok()
    }

    fn odd_response(&mut self) -> Response {
        let id = self.ids.next();
        let known = self.server.vaults.get(&self.vault).map(|v| v.head());
        let cursor = known.unwrap_or(Cursor(id));
        let pages = self.rng.below(4) as u32;
        let reply = match self.pick(14) {
            0 => Reply::FullRequired {
                snapshot: SnapshotId(id),
            },
            1 | 2 => Reply::Manifest {
                through: cursor,
                pages,
            },
            3 | 4 => {
                let from = self.pick(DEVICES);
                let confirmed = self.clients[from].replica.confirmed().changes();
                Reply::Page {
                    changes: confirmed.take(pages as usize).collect(),
                }
            }
            5 => Reply::Published,
            6 => Reply::Conflict,
            7 => Reply::CompactionRequired,
            8 => Reply::SnapshotGone,
            9 => Reply::ReadOnly,
            10 => Reply::NoSpace,
            11 => Reply::Closed(Closure::Shutdown),
            12 => Reply::Closed(Closure::Successor(self.vault)),
            _ => Reply::Unknown,
        };
        let restore_id = self.server.restore_id + u64::from(self.pick(12) == 0);
        Response { restore_id, reply }
    }

    /// The right answer as if others had written meanwhile, or with the receipt of something else.
    fn twist(&mut self, mut response: Response) -> Response {
        if let Reply::Changes { changes, receipt } = &mut response.reply {
            match self.rng.below(3) {
                0 => *receipt = Some(OpId(self.ids.next())),
                1 => changes.head = Cursor(self.ids.next()),
                _ if !changes.entries.is_empty() => {
                    let n = self.rng.below(changes.entries.len() as u64) as usize;
                    changes.head = changes.entries[n].cursor;
                }
                _ => {}
            }
        }
        response
    }

    /// Many edits at once, for batches at the limits.
    fn burst(&mut self, r: usize) -> Json {
        let time = self.time();
        let count = 40 + self.rng.below(60);
        let bytes = [0, 3_000 + self.rng.below(5_000)][self.pick(4).min(1)];
        for n in 0..count {
            let op = OpId(self.ids.next());
            let fields =
                BTreeMap::from([("a".to_owned(), Value::text("x".repeat(bytes as usize)))]);
            let key = RecordKey::new("many", n.to_string());
            let result = self.clients[r].replica.put(key, fields, op, time);
            result.expect("small enough");
        }
        json!({"do": "many", "with": [count, bytes], "time": [time.wall_ms, time.offset_ms]})
    }

    /// What happens at one device, or `None` if only the network or the service noticed.
    fn step(&mut self, r: usize) -> Option<Json> {
        if self.large && self.pick(60) == 0 {
            return Some(self.burst(r));
        }
        match self.pick(40) {
            n @ 0..=7 => {
                let time = self.time();
                let key = KEYS[self.pick(KEYS.len())];
                let field = FIELDS[self.pick(FIELDS.len())];
                let fields = fields(&mut self.rng, self.large);
                let op = OpId(self.ids.next());
                self.ids.used.clear();
                let replica = &mut self.clients[r].replica;
                Some(edit(replica, n as u64, key, fields, field, op, time))
            }
            // The exchange goes on by one stage.
            8..=30 => match self.flights[r].take() {
                None => {
                    let time = self.time();
                    let ids = &mut self.ids;
                    let request = self.clients[r].next_request(time, &mut || ids.next());
                    Some(self.ask(r, "ask", request, json!([time.wall_ms, time.offset_ms])))
                }
                Some(Flight {
                    request,
                    response: Some(response),
                }) => Some(self.answer(r, &request, response)),
                Some(Flight { request, .. }) => {
                    if self.pick(6) == 0 {
                        self.copies.push((r, request.clone()));
                    }
                    // Where a copy ends is the hardest to get right.
                    let ending =
                        self.clients[r].is_downloading() && matches!(request, Request::Read { .. });
                    let response = match self.pick(6) {
                        0 | 1 if self.odd && !ending => Some(self.odd_response()),
                        2 if self.odd || ending => self
                            .serve(r, &Message::Sync(request.clone()))
                            .map(|response| self.twist(response)),
                        3 | 4 if ending => self
                            .serve(r, &Message::Sync(request.clone()))
                            .map(|response| self.twist(response)),
                        _ => self.serve(r, &Message::Sync(request.clone())),
                    };
                    self.ids.used.clear();
                    self.flights[r] = response.map(|response| Flight {
                        request,
                        response: Some(response),
                    });
                    None
                }
            },
            31 => {
                self.flights[r] = None;
                None
            }
            32 => {
                if !self.copies.is_empty() {
                    let n = self.pick(self.copies.len());
                    let (from, request) = self.copies.remove(n);
                    self.serve(from, &Message::Sync(request));
                }
                None
            }
            33 | 34 if self.lazy && !self.clients[r].compaction_required() => None,
            33 | 34 => {
                let small = if self.pick(4) > 0 {
                    PER_PAGE
                } else {
                    Budget {
                        changes: PAGE.changes,
                        bytes: 300,
                    }
                };
                let budget = if self.large { PAGE } else { small };
                self.flights[r] = None;
                let ids = &mut self.ids;
                let request = self.clients[r].compaction(budget, &mut || ids.next());
                let limit = |n: usize| (n < usize::MAX).then_some(n);
                Some(self.ask(
                    r,
                    "compact",
                    request,
                    json!([limit(budget.changes), limit(budget.bytes)]),
                ))
            }
            // The program ends, and starts again from what it has stored.
            35 => {
                self.flights[r] = None;
                let old = &self.clients[r];
                let download: Option<StoredDownload> = old.download();
                self.clients[r] = Client::from_stored(
                    &old.small_state(),
                    old.replica.confirmed().clone(),
                    old.replica.outbox().to_vec(),
                    download,
                )
                .expect("just stored");
                Some(json!({"do": "reload"}))
            }
            36 => {
                self.now += self.rng.below(3) * self.rng.below(600_000);
                self.server.reclaim(self.now);
                None
            }
            37 => {
                match self.pick(4) {
                    0 => self.backup = self.server.clone(),
                    1 => {
                        let id = self.server.restore_id + 1;
                        let journal = self.server.transitions.clone();
                        self.server = Server::restored(&self.backup, &journal, id);
                    }
                    _ => {
                        self.serve(r, &Message::Confirm(self.vault));
                    }
                }
                None
            }
            38 => self.replace(r),
            _ => match self.pick(4) {
                0 => {
                    self.clients[r].retry_space();
                    Some(json!({"do": "retry"}))
                }
                1 => {
                    self.flights[r] = None;
                    let id = ReplicaId(self.ids.next());
                    self.clients[r].restored_locally(id);
                    Some(json!({"do": "clone", "id": hex(id.0)}))
                }
                // Connected again after it was removed.
                _ if self.clients[r].status() != Status::Connected => {
                    self.flights[r] = None;
                    self.clients[r].follow(self.vault);
                    Some(json!({"do": "follow", "vault": hex(self.vault.0)}))
                }
                _ => None,
            },
        }
    }

    fn ask(&mut self, r: usize, name: &str, request: Option<Request>, with: Json) -> Json {
        let asked = request.as_ref().map(request_value);
        self.seen
            .insert(format!("{name} {}", asked.as_ref().map_or("-", |a| a.0)));
        if self.clients[r].is_out_of_space() && matches!(request, Some(Request::Append { .. })) {
            self.seen.insert("deletions in a full vault".to_owned());
        }
        self.flights[r] = request.map(|request| Flight {
            request,
            response: None,
        });
        json!({
            "do": name,
            "with": with,
            "result": asked.map(|(name, value)| json!([name, short(&value)])),
        })
    }

    fn answer(&mut self, r: usize, request: &Request, response: Response) -> Json {
        let time = self.time();
        let restore_id = hex(response.restore_id.to_be_bytes());
        let (name, reply) = reply_value(&response.reply);
        self.seen
            .insert(format!("{} -> {name}", request_value(request).0));
        let ids = &mut self.ids;
        self.clients[r].handle(request, response, time, &mut || ids.next());
        json!({
            "do": "answer",
            "time": [time.wall_ms, time.offset_ms],
            "restore_id": restore_id,
            "reply": hex(cbor::encode(&reply).expect("small")),
        })
    }

    /// A device that has read everything replaces the vault, without some of the others.
    fn replace(&mut self, r: usize) -> Option<Json> {
        let client = &self.clients[r];
        let head = self.server.vaults.get(&self.vault)?.head();
        if client.vault() != self.vault || client.cursor() != Some(head) {
            return None;
        }
        let view = client.replica.confirmed().clone();
        let mut members = BTreeSet::from([r]);
        for other in 0..DEVICES {
            if self.pick(3) > 0 {
                members.insert(other);
            }
        }
        let successor = VaultId(self.ids.next());
        let snapshot = SnapshotId(self.ids.next());
        let plan = Plan {
            op_id: OpId(self.ids.next()),
            source: self.vault,
            head,
            successor,
            snapshot,
            view: view.clone(),
            roster: Roster {
                members,
                admins: BTreeSet::from([r]),
            },
        };
        let response = self.serve(r, &Message::Replace(plan))?;
        self.ids.used.clear();
        let Reply::Manifest { through, .. } = response.reply else {
            return None;
        };
        self.vault = successor;
        self.flights[r] = None;
        let changes: Vec<_> = view.changes().collect();
        let time = self.time();
        let ids = &mut self.ids;
        self.clients[r].adopt(successor, view, through, snapshot, time, &mut || ids.next());
        Some(json!({
            "do": "adopt",
            "vault": hex(successor.0),
            "changes": hex(encode_changes(&changes).expect("small")),
            "cursor": hex(through.0),
            "snapshot": hex(snapshot.0),
            "time": [time.wall_ms, time.offset_ms],
        }))
    }
}

/// One random exchange, and the kinds of things that happened.
pub fn exchange(seed: u64, steps: usize, large: bool, odd: bool) -> (Json, BTreeSet<String>) {
    let mut ids = Ids {
        count: seed << 20,
        used: Vec::new(),
    };
    let vault = VaultId(ids.next());
    let first = SnapshotId(ids.next());
    let server = Server::new(vault, first, [7; 8], None);
    let devices = [[0xa0; 16], [0x0b; 16], [0xff; 16]].map(ReplicaId);
    let mut world = World {
        rng: Rng::new(seed),
        ids,
        large,
        odd,
        lazy: seed % 4 == 1,
        now: EARLIEST_PLAUSIBLE_MS + 1_000_000,
        clients: devices
            .iter()
            .map(|id| Client::new(Replica::new(*id), vault))
            .collect(),
        flights: (0..DEVICES).map(|_| None).collect(),
        copies: Vec::new(),
        backup: server.clone(),
        server,
        vault,
        seen: BTreeSet::new(),
    };
    let mut out = Vec::new();
    while out.len() < steps {
        world.now += world.rng.below(3) * world.rng.below(20_000);
        let r = world.pick(DEVICES);
        world.ids.used.clear();
        let Some(mut step) = world.step(r) else {
            continue;
        };
        let client = &world.clients[r];
        if step["do"] != "clone" && !world.ids.used.is_empty() {
            step["ids"] = json!(world.ids.used.iter().map(hex).collect::<Vec<_>>());
        }
        step["device"] = json!(r);
        step["state"] = json!([digest(&client.replica), small(client)]);
        out.push(step);
    }
    let kept: BTreeMap<_, _> = [
        ("seed", json!(seed)),
        ("vault", json!(hex(vault.0))),
        (
            "devices",
            json!(devices.iter().map(|id| hex(id.0)).collect::<Vec<_>>()),
        ),
        ("steps", json!(out)),
    ]
    .into();
    (json!(kept), world.seen)
}
