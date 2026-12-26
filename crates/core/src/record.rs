//! One record's state and the merge rule (plan, section 4).
//!
//! Full records, partial patches and deletion markers are the same type. A patch is a live state
//! that names only some fields, so merging needs no notion of "which kind of message was this".

use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::cbor::{self, Error, Value};
use crate::hlc::Stamp;
use crate::ids::ReplicaId;

/// A record's deletion history: the highest deletion counter observed from each replica.
///
/// Zero components are never stored, so equality is the protocol's comparison.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeletionVector(BTreeMap<ReplicaId, u64>);

impl DeletionVector {
    pub fn get(&self, replica: ReplicaId) -> u64 {
        self.0.get(&replica).copied().unwrap_or(0)
    }

    pub fn set(&mut self, replica: ReplicaId, counter: u64) {
        if counter == 0 {
            self.0.remove(&replica);
        } else {
            self.0.insert(replica, counter);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (ReplicaId, u64)> + '_ {
        self.0.iter().map(|(r, n)| (*r, *n))
    }

    /// Raises this vector to the componentwise maximum of both.
    pub fn join(&mut self, other: &DeletionVector) {
        for (replica, counter) in other.iter() {
            if counter > self.get(replica) {
                self.0.insert(replica, counter);
            }
        }
    }

    /// Every component is at least the other's.
    pub fn covers(&self, other: &DeletionVector) -> bool {
        other.iter().all(|(r, n)| self.get(r) >= n)
    }

    /// The vector after `replica` deletes the record.
    pub fn deleted_by(&self, replica: ReplicaId) -> DeletionVector {
        let mut next = self.clone();
        next.set(replica, self.get(replica) + 1);
        next
    }
}

/// How deep arrays and maps in one field may be nested. Batches, pages, exports and what a device
/// stores put up to eight levels around a value, and [`cbor::MAX_DEPTH`] counts those too.
pub const MAX_VALUE_DEPTH: usize = 16;

fn fits(value: &Value, levels: usize) -> bool {
    match value {
        Value::Array(items) => levels > 0 && items.iter().all(|v| fits(v, levels - 1)),
        Value::Map(map) => levels > 0 && map.values().all(|v| fits(v, levels - 1)),
        _ => true,
    }
}

/// What a write does to one field. Storing null and clearing the field are different things.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldOp {
    Set(Value),
    Clear,
}

impl FieldOp {
    /// The bytes compared when two stamps are identical.
    pub fn encoded(&self) -> Result<Vec<u8>, Error> {
        cbor::encode(&self.to_value())
    }

    /// Whether this may be part of a change.
    pub fn check(&self) -> Result<(), Error> {
        match self {
            FieldOp::Set(value) if !fits(value, MAX_VALUE_DEPTH) => Err(Error::TooDeep),
            _ => self.encoded().map(|_| ()),
        }
    }

    fn to_value(&self) -> Value {
        match self {
            FieldOp::Clear => Value::Array(vec![Value::Int(0)]),
            FieldOp::Set(value) => Value::Array(vec![Value::Int(1), value.clone()]),
        }
    }

    fn from_value(value: &Value) -> Result<FieldOp, Error> {
        match value.as_array()? {
            [Value::Int(0)] => Ok(FieldOp::Clear),
            [Value::Int(1), v] if !fits(v, MAX_VALUE_DEPTH) => Err(Error::TooDeep),
            [Value::Int(1), v] => Ok(FieldOp::Set(v.clone())),
            _ => Err(Error::Shape("unknown field operation")),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FieldWrite {
    pub stamp: Stamp,
    pub op: FieldOp,
}

impl FieldWrite {
    /// Protocol order: stamp first, then the encoded operation as unsigned bytes.
    ///
    /// Values are checked for encodability before they enter a replica. If one is not, it orders
    /// lowest instead of failing the merge.
    pub fn order(&self, other: &FieldWrite) -> Ordering {
        self.stamp.cmp(&other.stamp).then_with(|| {
            if self.op == other.op {
                return Ordering::Equal;
            }
            let bytes = |w: &FieldWrite| w.op.encoded().unwrap_or_default();
            bytes(self).cmp(&bytes(other))
        })
    }
}

pub type Fields = BTreeMap<String, FieldWrite>;

/// Liveness is explicit. A live record may have no fields at all: saving a film by its catalogue
/// ID alone is a normal edit.
#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Deleted,
    Live(Fields),
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecordState {
    pub vector: DeletionVector,
    pub body: Body,
}

impl RecordState {
    pub fn deleted(vector: DeletionVector) -> RecordState {
        RecordState {
            vector,
            body: Body::Deleted,
        }
    }

    pub fn live(vector: DeletionVector, fields: Fields) -> RecordState {
        RecordState {
            vector,
            body: Body::Live(fields),
        }
    }

    /// Deleted with an empty vector says nothing, the same as no record at all.
    pub fn is_vacuous(&self) -> bool {
        self.vector.is_empty() && self.body == Body::Deleted
    }

    pub fn is_live(&self) -> bool {
        matches!(self.body, Body::Live(_))
    }

    /// The values of a record that is not deleted, as an application sees them.
    pub fn values(&self) -> Option<BTreeMap<String, Value>> {
        let set = self
            .fields()?
            .iter()
            .filter_map(|(name, write)| match &write.op {
                FieldOp::Set(value) => Some((name.clone(), value.clone())),
                FieldOp::Clear => None,
            });
        Some(set.collect())
    }

    pub fn fields(&self) -> Option<&Fields> {
        match &self.body {
            Body::Live(fields) => Some(fields),
            Body::Deleted => None,
        }
    }

    /// The merge rule. A side contributes its fields only if its vector equals the componentwise
    /// maximum; if neither side does, the record is deleted.
    pub fn merge(&mut self, other: &RecordState) {
        let mut vector = self.vector.clone();
        vector.join(&other.vector);
        if self.vector != vector {
            self.body = Body::Deleted;
        }
        if let Body::Live(theirs) = &other.body
            && other.vector == vector
        {
            match &mut self.body {
                Body::Live(ours) => merge_fields(ours, theirs),
                Body::Deleted => self.body = Body::Live(theirs.clone()),
            }
        }
        self.vector = vector;
    }

    /// Merging `other` in would change nothing.
    pub fn subsumes(&self, other: &RecordState) -> bool {
        if !self.vector.covers(&other.vector) {
            return false;
        }
        if self.vector != other.vector {
            return true;
        }
        match (&self.body, &other.body) {
            (_, Body::Deleted) => true,
            (Body::Deleted, Body::Live(_)) => false,
            (Body::Live(ours), Body::Live(theirs)) => theirs.iter().all(|(name, write)| {
                ours.get(name)
                    .is_some_and(|mine| mine.order(write) != Ordering::Less)
            }),
        }
    }

    /// `[vector, null | {field: [ms, counter, replica, op]}]`, the vector as sorted pairs.
    pub fn to_value(&self) -> Result<Value, Error> {
        let vector = self
            .vector
            .iter()
            .map(|(r, n)| Ok(Value::Array(vec![Value::bytes(r.0), Value::uint(n)?])))
            .collect::<Result<_, Error>>()?;
        let body = match &self.body {
            Body::Deleted => Value::Null,
            Body::Live(fields) => Value::Map(
                fields
                    .iter()
                    .map(|(name, w)| {
                        let write = Value::Array(vec![
                            Value::uint(w.stamp.ms)?,
                            Value::Int(i64::from(w.stamp.counter)),
                            Value::bytes(w.stamp.replica.0),
                            w.op.to_value(),
                        ]);
                        Ok((name.clone(), write))
                    })
                    .collect::<Result<_, Error>>()?,
            ),
        };
        Ok(Value::Array(vec![Value::Array(vector), body]))
    }

    pub fn from_value(value: &Value) -> Result<RecordState, Error> {
        let [vector, body] = value.as_array()? else {
            return Err(Error::Shape("a record state has two parts"));
        };
        let mut parsed = DeletionVector::default();
        let mut previous = None;
        for pair in vector.as_array()? {
            let [replica, counter] = pair.as_array()? else {
                return Err(Error::Shape("a deletion entry has two parts"));
            };
            let replica = ReplicaId(replica.as_fixed()?);
            let counter = counter.as_uint()?;
            if counter == 0 || previous.is_some_and(|p| p >= replica) {
                return Err(Error::NotCanonical);
            }
            previous = Some(replica);
            parsed.set(replica, counter);
        }
        let body = match body {
            Value::Null => Body::Deleted,
            Value::Map(fields) => Body::Live(
                fields
                    .iter()
                    .map(|(name, write)| {
                        let [ms, counter, replica, op] = write.as_array()? else {
                            return Err(Error::Shape("a field write has four parts"));
                        };
                        let stamp = Stamp {
                            ms: ms.as_uint()?,
                            counter: u32::try_from(counter.as_uint()?)
                                .map_err(|_| Error::Shape("stamp counter exceeds 32 bits"))?,
                            replica: ReplicaId(replica.as_fixed()?),
                        };
                        let op = FieldOp::from_value(op)?;
                        Ok((name.clone(), FieldWrite { stamp, op }))
                    })
                    .collect::<Result<_, Error>>()?,
            ),
            _ => return Err(Error::Shape("a record body is null or a map")),
        };
        Ok(RecordState {
            vector: parsed,
            body,
        })
    }
}

fn merge_fields(ours: &mut Fields, theirs: &Fields) {
    for (name, write) in theirs {
        match ours.get_mut(name) {
            Some(mine) if mine.order(write) != Ordering::Less => {}
            Some(mine) => *mine = write.clone(),
            None => {
                ours.insert(name.clone(), write.clone());
            }
        }
    }
}
