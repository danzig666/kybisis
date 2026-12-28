//! Connecting two devices through a relay that nobody has to trust (`spec/PROTOCOL.md` section 14).
//!
//! **Not reviewed independently.** The two sides are [`Invitation`] and [`Reader`]. Each step
//! consumes the one before it, so a message out of order has nothing to be given to. Both end in a
//! [`Meeting`], which lets access through only after both users have confirmed.

use std::fmt;

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305 as Cipher, Nonce};
use hkdf::Hkdf;
use hpke::aead::ChaCha20Poly1305;
use hpke::kdf::HkdfSha256;
use hpke::kem::X25519HkdfSha256;
use hpke::{Deserializable, HpkeError, OpModeR, OpModeS, PskBundle, Serializable};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::cbor::{self, Error, Value};
use crate::delivery::{Access, DeliveryKey, ENC, Encapped, Public, Supplied};
use crate::ids::VaultId;
use crate::spake2::{self, Exchange, Keys, POINT, Role};

/// Largest message a relay passes on.
pub const MAX_MESSAGE: usize = 4096;
const TAG: usize = 16;
const PSK_ID: &[u8] = b"ky1/connect";

/// Why an exchange is over. None of these can be continued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Broken {
    /// A message did not come from the device whose code was read, or not unchanged.
    Forged,
    /// The other side does not know the digits. That was its only attempt.
    WrongDigits,
    /// The other device sent something that does not belong here.
    Unexpected,
    /// The other user said no.
    Declined,
    /// This would send or take access before both users confirmed.
    NotConfirmed,
}

impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Broken::Forged => "the connection to the other device cannot be trusted",
            Broken::WrongDigits => "the digits were not the same; show new ones",
            Broken::Unexpected => "the other device answered in an unknown way",
            Broken::Declined => "the other device declined",
            Broken::NotConfirmed => "both devices have to confirm first",
        })
    }
}

impl std::error::Error for Broken {}

impl From<Error> for Broken {
    fn from(_: Error) -> Broken {
        Broken::Unexpected
    }
}

impl From<HpkeError> for Broken {
    fn from(_: HpkeError) -> Broken {
        Broken::Forged
    }
}

/// The vault a device is connected to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    pub vault: VaultId,
    pub generation: u64,
    /// The role an administrator offers, `true` for administrator. A member can offer nothing.
    pub gives: Option<bool>,
}

/// What a device brings along.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holding {
    /// No vault, and no service that would let this device make one without asking.
    Nothing,
    /// It could make a vault. If both could, the one with the higher number does, because that device
    /// manages the others from then on. See [`SHARED`] and [`PERSONAL`].
    Could(u64),
    Vault(Held),
}

/// A television or another device that anyone in the room can use.
pub const SHARED: u64 = 1;
/// A phone or a computer.
pub const PERSONAL: u64 = 2;

/// The app of a device that manages others, whatever their app is. Once it is let in, it belongs to that app.
pub const ANY: &str = "*";

/// What a device says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Introduction {
    pub app: String,
    pub name: String,
    pub delivery_pub: [u8; 32],
    pub holds: Holding,
}

impl Introduction {
    fn to_value(&self) -> Result<Value, Error> {
        let holds = match &self.holds {
            Holding::Nothing => Value::Null,
            Holding::Could(suited) => Value::uint(*suited)?,
            Holding::Vault(held) => Value::Array(vec![
                Value::bytes(held.vault.0),
                Value::uint(held.generation)?,
                held.gives.map_or(Value::Null, Value::Bool),
            ]),
        };
        Ok(Value::Array(vec![
            Value::text(&self.app),
            Value::text(&self.name),
            Value::bytes(self.delivery_pub),
            holds,
        ]))
    }

    fn from_value(value: &Value) -> Result<Introduction, Error> {
        let [app, name, key, holds] = value.as_array()? else {
            return Err(Error::Shape("an introduction has four parts"));
        };
        let holds = match holds {
            Value::Null => Holding::Nothing,
            Value::Int(_) => Holding::Could(holds.as_uint()?),
            held => {
                let [vault, generation, gives] = held.as_array()? else {
                    return Err(Error::Shape("a vault has three parts"));
                };
                Holding::Vault(Held {
                    vault: VaultId(vault.as_fixed()?),
                    generation: generation.as_uint()?,
                    gives: match gives {
                        Value::Null => None,
                        Value::Bool(role) => Some(*role),
                        _ => return Err(Error::Shape("a role is true, false or null")),
                    },
                })
            }
        };
        Ok(Introduction {
            app: app.as_text()?.to_owned(),
            name: name.as_text()?.to_owned(),
            delivery_pub: key.as_fixed()?,
            holds,
        })
    }
}

/// What two devices can do for each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// This device gives access, `true` for the administrator role.
    Give(bool),
    /// This device makes a vault first, manages it, and lets the other one read and change it.
    Found,
    /// This device receives access.
    Take(bool),
    DifferentApps,
    /// Neither has one to share or could make one.
    NoVault,
    TwoVaults,
    SameVault,
    /// The only device with a vault is a member and cannot let anyone in.
    NoAdministrator,
}

/// `reads` tells whether this device is the reader. Of two that are equally suited, that one makes
/// the vault: someone is using it right now.
pub fn plan(own: &Introduction, other: &Introduction, reads: bool) -> Plan {
    if own.app != other.app {
        // One that manages joins as an administrator, and only a vault that is there already.
        let (holds, role) = match (own.app.as_str(), other.app.as_str()) {
            (ANY, _) => (other.holds, Plan::Take(true)),
            (_, ANY) => (own.holds, Plan::Give(true)),
            _ => return Plan::DifferentApps,
        };
        return match holds {
            Holding::Vault(held) if held.gives.is_some() => role,
            Holding::Vault(_) => Plan::NoAdministrator,
            _ => Plan::NoVault,
        };
    }
    match (own.holds, other.holds) {
        (Holding::Vault(a), Holding::Vault(b)) if a.vault == b.vault => Plan::SameVault,
        (Holding::Vault(_), Holding::Vault(_)) => Plan::TwoVaults,
        (Holding::Vault(held), _) => held.gives.map_or(Plan::NoAdministrator, Plan::Give),
        (_, Holding::Vault(held)) => held.gives.map_or(Plan::NoAdministrator, Plan::Take),
        (Holding::Nothing, Holding::Nothing) => Plan::NoVault,
        (Holding::Could(_), Holding::Nothing) => Plan::Found,
        (Holding::Nothing, Holding::Could(_)) => Plan::Take(false),
        (Holding::Could(a), Holding::Could(b)) if (a, reads) > (b, !reads) => Plan::Found,
        (Holding::Could(_), Holding::Could(_)) => Plan::Take(false),
    }
}

/// Access to a vault, as it travels to a new device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Granted {
    /// Where the vault is. It need not be where the relay is.
    pub origin: String,
    pub vault: VaultId,
    pub generation: u64,
    pub admin_pub: [u8; 32],
    pub access: Access,
}

/// What follows after both sides know each other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    Yes,
    Grant(Granted),
    Done,
}

fn derive<const N: usize>(ikm: &[u8], salt: Option<&[u8]>, info: &[u8]) -> [u8; N] {
    let mut out = [0; N];
    Hkdf::<Sha256>::new(salt, ikm)
        .expand(info, &mut out)
        .expect("a short output");
    out
}

/// What the QR code carries. Knowing it is not enough to connect: the users still compare.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct ConnectCode([u8; 64]);

impl fmt::Debug for ConnectCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConnectCode(..)")
    }
}

impl ConnectCode {
    pub fn new(bytes: [u8; 64]) -> ConnectCode {
        ConnectCode(bytes)
    }

    pub fn expose(&self) -> &[u8; 64] {
        &self.0
    }

    fn secret(&self) -> &[u8] {
        &self.0[..32]
    }

    fn public(&self) -> &[u8] {
        &self.0[32..]
    }

    /// Names the exchange at the relay, which learns nothing else about the code from it.
    pub fn join(&self) -> [u8; 16] {
        derive(self.secret(), None, b"ky1/connect-join")
    }

    fn info(&self) -> Vec<u8> {
        cbor::encode(&Value::Array(vec![
            Value::text("ky1"),
            Value::text("connect"),
            Value::bytes(self.public()),
        ]))
        .expect("text and bytes")
    }

    fn psk(&self) -> PskBundle<'_> {
        PskBundle::new(self.secret(), PSK_ID).expect("neither is empty")
    }
}

/// What someone types who cannot scan. The first digits, the **locator**, find the exchange at the
/// relay, which gave them out. The last five are the secret, and never leave the two devices.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct Digits(String);

const SECRET_DIGITS: usize = 5;

impl fmt::Debug for Digits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Digits(..)")
    }
}

/// Whether a relay may give this out as a locator.
pub fn is_locator(text: &str) -> bool {
    (3..=5).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

impl Digits {
    /// `random` must be fresh from the host's cryptographic random generator.
    pub fn new(locator: &str, random: [u8; 8]) -> Option<Digits> {
        let secret = u64::from_be_bytes(random) % 100_000;
        is_locator(locator).then(|| Digits(format!("{locator}{secret:05}")))
    }

    /// Reads what was typed, with any spaces and hyphens. Leading zeros count.
    pub fn parse(text: &str) -> Option<Digits> {
        let digits: String = text.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
        let digits = Digits(digits);
        let locator = digits.0.len().checked_sub(SECRET_DIGITS)?;
        let secret_is_fine = digits.0.bytes().skip(locator).all(|b| b.is_ascii_digit());
        (secret_is_fine && is_locator(digits.0.get(..locator)?)).then_some(digits)
    }

    /// For the relay.
    pub fn locator(&self) -> &str {
        &self.0[..self.0.len() - SECRET_DIGITS]
    }

    /// In groups of three, as the screen shows them.
    pub fn grouped(&self) -> Zeroizing<String> {
        let groups: Vec<&str> = self
            .0
            .as_bytes()
            .chunks(3)
            .map(|g| std::str::from_utf8(g).expect("digits"))
            .collect();
        Zeroizing::new(groups.join("-"))
    }

    /// Slow hashing would add nothing. Nobody but the other device gets anything to test a guess
    /// with, and that only once.
    fn exchange(&self, role: Role, random: &[u8; 48]) -> Exchange {
        let info = cbor::encode(&Value::Array(vec![
            Value::text("ky1"),
            Value::text("connect-digits"),
            Value::text(self.locator()),
        ]))
        .expect("text");
        let secret = &self.0.as_bytes()[self.locator().len()..];
        let w = Zeroizing::new(derive::<48>(secret, None, &info));
        Exchange::new(role, spake2::scalar(&w), spake2::scalar(random))
    }
}

/// The reader is A of RFC 9382, the display B.
const NAMES: [&[u8]; 2] = [b"reader", b"display"];

/// The reader's side of digits, waiting for the display's point.
#[derive(Debug)]
pub struct DigitReader(Exchange);

/// The reader has sent its proof that it knows the digits, and waits for the display's.
#[derive(Debug)]
pub struct Proving(Keys);

/// The display waits for the reader's proof, and has none of its own to show before that.
#[derive(Debug)]
pub struct Doubting(Keys);

fn channel(keys: &Keys, proof: &[u8]) -> Result<Channel, Broken> {
    if !keys.accepts(proof) {
        return Err(Broken::WrongDigits);
    }
    let lines = Lines::new(|context, out| {
        out.copy_from_slice(&derive::<32>(&keys.key, None, context));
        Ok(())
    })?;
    Ok(Channel(lines))
}

/// Both sides have proved that they know the digits. From here on it goes on like with a QR code.
pub struct Channel(Lines);

impl fmt::Debug for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Channel(..)")
    }
}

impl DigitReader {
    /// Returns the first message to send. `random` must be fresh from the host's cryptographic
    /// random generator.
    pub fn new(digits: &Digits, random: &[u8; 48]) -> (DigitReader, Vec<u8>) {
        let exchange = digits.exchange(Role::A, random);
        let point = exchange.point().to_vec();
        (DigitReader(exchange), point)
    }

    /// Takes the display's point and returns this side's proof.
    pub fn prove(self, message: &[u8]) -> Result<(Proving, Vec<u8>), Broken> {
        let keys = self.0.finish(message, NAMES).ok_or(Broken::Unexpected)?;
        let proof = keys.proof.to_vec();
        Ok((Proving(keys), proof))
    }
}

impl Proving {
    pub fn check(self, proof: &[u8]) -> Result<Channel, Broken> {
        channel(&self.0, proof)
    }
}

impl Doubting {
    /// Takes the reader's proof and returns this side's.
    pub fn check(self, proof: &[u8]) -> Result<(Channel, Vec<u8>), Broken> {
        Ok((channel(&self.0, proof)?, self.0.proof.to_vec()))
    }
}

impl Channel {
    /// The reader's side goes on. `nonce` must be fresh and random.
    pub fn introduce(
        self,
        own: Introduction,
        nonce: [u8; 32],
    ) -> Result<(Reader, Vec<u8>), Broken> {
        Reader::over(self.0, &[], own, nonce)
    }

    /// The display's side goes on, with the reader's introduction.
    pub fn answer(
        self,
        message: &[u8],
        own: Introduction,
        nonce: [u8; 32],
    ) -> Result<(Answered, Vec<u8>), Broken> {
        Answered::over(self.0, message, 0, own, nonce)
    }
}

/// One direction of the channel.
#[derive(Zeroize, ZeroizeOnDrop)]
struct Line {
    key: [u8; 32],
    #[zeroize(skip)]
    count: u64,
}

impl Line {
    fn nonce(&mut self) -> Nonce {
        let mut nonce = [0; 12];
        nonce[4..].copy_from_slice(&self.count.to_be_bytes());
        self.count += 1;
        nonce.into()
    }

    fn seal(&mut self, parts: Vec<Value>) -> Result<Vec<u8>, Broken> {
        let plaintext = Zeroizing::new(cbor::encode(&Value::Array(parts))?);
        if plaintext.len() + TAG + ENC > MAX_MESSAGE {
            return Err(Broken::Unexpected);
        }
        let nonce = self.nonce();
        Ok(Cipher::new(&self.key.into())
            .encrypt(&nonce, plaintext.as_slice())
            .expect("the message is short"))
    }

    fn open(&mut self, sealed: &[u8]) -> Result<(String, Vec<Value>), Broken> {
        let nonce = self.nonce();
        let plaintext = Cipher::new(&self.key.into())
            .decrypt(&nonce, sealed)
            .map(Zeroizing::new)
            .map_err(|_| Broken::Forged)?;
        let Value::Array(mut parts) = cbor::decode(&plaintext)? else {
            return Err(Broken::Unexpected);
        };
        if parts.is_empty() {
            return Err(Broken::Unexpected);
        }
        let name = parts.remove(0).as_text()?.to_owned();
        Ok((name, parts))
    }
}

struct Lines {
    reader: Line,
    display: Line,
    compare: Zeroizing<[u8; 32]>,
}

impl Lines {
    fn new(export: impl Fn(&[u8], &mut [u8]) -> Result<(), HpkeError>) -> Result<Lines, Broken> {
        let line = |context: &[u8]| -> Result<Line, Broken> {
            let mut key = [0; 32];
            export(context, &mut key)?;
            Ok(Line { key, count: 0 })
        };
        let mut compare = Zeroizing::new([0; 32]);
        export(b"ky1 compare", &mut compare[..])?;
        Ok(Lines {
            reader: line(b"ky1 reader")?,
            display: line(b"ky1 display")?,
            compare,
        })
    }

    fn value(
        &self,
        reader_nonce: &[u8; 32],
        display_nonce: &[u8; 32],
        transcript: [&[u8]; 2],
    ) -> u32 {
        let ikm = Zeroizing::new([&self.compare[..], reader_nonce, display_nonce].concat());
        let salt = Sha256::digest(transcript.concat());
        let bytes = derive(&ikm, Some(&salt), b"ky1/connect-value");
        (u64::from_be_bytes(bytes) % 1_000_000) as u32
    }
}

fn hello(nonce: Value, own: &Introduction) -> Result<Vec<Value>, Broken> {
    Ok(vec![
        Value::text("hello"),
        Value::Int(1),
        nonce,
        own.to_value()?,
    ])
}

fn read_hello(line: &mut Line, sealed: &[u8]) -> Result<([u8; 32], Introduction), Broken> {
    let (name, parts) = line.open(sealed)?;
    let [Value::Int(1), nonce, device] = &parts[..] else {
        return Err(Broken::Unexpected);
    };
    if name != "hello" {
        return Err(Broken::Unexpected);
    }
    Ok((nonce.as_fixed()?, Introduction::from_value(device)?))
}

/// The display's side, from showing the code until a reader appears.
///
/// It is good for one attempt, by either way: whatever takes the first message also takes this.
pub struct Invitation {
    code: ConnectCode,
    key: DeliveryKey,
    digits: Option<Digits>,
}

impl fmt::Debug for Invitation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Invitation(..)")
    }
}

impl Invitation {
    /// Both arrays must be fresh from the host's cryptographic random generator.
    pub fn new(secret: [u8; 32], key: [u8; 32]) -> Invitation {
        let key = DeliveryKey::new(key);
        let mut code = [0; 64];
        code[..32].copy_from_slice(&secret);
        code[32..].copy_from_slice(&key.public());
        Invitation {
            code: ConnectCode(code),
            key,
            digits: None,
        }
    }

    /// The same invitation, also for someone who types.
    pub fn with_digits(self, digits: Digits) -> Invitation {
        Invitation {
            digits: Some(digits),
            ..self
        }
    }

    pub fn digits(&self) -> Option<&Digits> {
        self.digits.as_ref()
    }

    /// Whether the reader's first message comes from someone who typed the digits. That from a QR
    /// code is always longer.
    pub fn was_typed(&self, message: &[u8]) -> bool {
        self.digits.is_some() && message.len() == POINT
    }

    /// Takes the first message of a reader that has the digits, and returns this side's point. Its
    /// proof has to wait for the reader's. `random` must be fresh from the host's cryptographic
    /// random generator.
    pub fn exchange(
        self,
        message: &[u8],
        random: &[u8; 48],
    ) -> Result<(Doubting, Vec<u8>), Broken> {
        let digits = self.digits.ok_or(Broken::Unexpected)?;
        let exchange = digits.exchange(Role::B, random);
        let point = exchange.point().to_vec();
        let keys = exchange.finish(message, NAMES).ok_or(Broken::Unexpected)?;
        Ok((Doubting(keys), point))
    }

    pub fn code(&self) -> &ConnectCode {
        &self.code
    }

    /// Takes the reader's first message and returns the answer to it.
    pub fn answer(
        self,
        message: &[u8],
        own: Introduction,
        nonce: [u8; 32],
    ) -> Result<(Answered, Vec<u8>), Broken> {
        let (enc, _) = message.split_at_checked(ENC).ok_or(Broken::Forged)?;
        let context = hpke::setup_receiver::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
            &OpModeR::Psk(self.code.psk()),
            &self.key.private(),
            &Encapped::from_bytes(enc)?,
            &self.code.info(),
        )?;
        let lines = Lines::new(|info, out| context.export(info, out))?;
        Answered::over(lines, message, ENC, own, nonce)
    }
}

/// The display has answered. The reader still has to open its commitment.
pub struct Answered {
    commitment: [u8; 32],
    nonce: [u8; 32],
    messages: [Vec<u8>; 2],
    lines: Lines,
    own: Introduction,
    other: Introduction,
}

impl fmt::Debug for Answered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Answered(..)")
    }
}

impl Answered {
    /// The reader's *hello* starts at `at` in its message.
    fn over(
        mut lines: Lines,
        message: &[u8],
        at: usize,
        own: Introduction,
        nonce: [u8; 32],
    ) -> Result<(Answered, Vec<u8>), Broken> {
        let (commitment, other) = read_hello(&mut lines.reader, &message[at..])?;
        let reply = lines.display.seal(hello(Value::bytes(nonce), &own)?)?;
        let answered = Answered {
            commitment,
            nonce,
            messages: [message.to_vec(), reply.clone()],
            lines,
            own,
            other,
        };
        Ok((answered, reply))
    }

    pub fn meet(mut self, message: &[u8]) -> Result<Meeting, Broken> {
        let (name, parts) = self.lines.reader.open(message)?;
        let ("open", [nonce]) = (name.as_str(), &parts[..]) else {
            return Err(Broken::Unexpected);
        };
        let nonce: [u8; 32] = nonce.as_fixed()?;
        if Sha256::digest(nonce)[..] != self.commitment {
            return Err(Broken::Forged);
        }
        let transcript = [&self.messages[0][..], &self.messages[1][..]];
        let value = self.lines.value(&nonce, &self.nonce, transcript);
        Ok(Meeting::new(
            self.own,
            self.other,
            false,
            value,
            self.lines.display,
            self.lines.reader,
        ))
    }
}

/// The reader's side, waiting for the answer of the device whose code it read.
pub struct Reader {
    lines: Lines,
    nonce: [u8; 32],
    message: Vec<u8>,
    own: Introduction,
}

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Reader(..)")
    }
}

impl Reader {
    /// Returns the first message to send. Both arrays must be fresh from the host's cryptographic
    /// random generator.
    pub fn new(
        code: &ConnectCode,
        own: Introduction,
        nonce: [u8; 32],
        random: [u8; 32],
    ) -> Result<(Reader, Vec<u8>), Broken> {
        let (enc, context) =
            hpke::setup_sender_with_rng::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
                &OpModeS::Psk(code.psk()),
                &Public::from_bytes(code.public())?,
                &code.info(),
                &mut Supplied::new(random),
            )?;
        let lines = Lines::new(|info, out| context.export(info, out))?;
        Reader::over(lines, enc.to_bytes().as_slice(), own, nonce)
    }

    /// `before` goes in front of the *hello* in the first message.
    fn over(
        mut lines: Lines,
        before: &[u8],
        own: Introduction,
        nonce: [u8; 32],
    ) -> Result<(Reader, Vec<u8>), Broken> {
        let commitment = Value::bytes(Sha256::digest(nonce).to_vec());
        let sealed = lines.reader.seal(hello(commitment, &own)?)?;
        let message = [before, &sealed].concat();
        let reader = Reader {
            lines,
            nonce,
            message: message.clone(),
            own,
        };
        Ok((reader, message))
    }

    /// Takes the display's answer. Returns the message that opens the commitment, which has to be
    /// sent before anything else.
    pub fn meet(mut self, message: &[u8]) -> Result<(Meeting, Vec<u8>), Broken> {
        let (nonce, other) = read_hello(&mut self.lines.display, message)?;
        let open = vec![Value::text("open"), Value::bytes(self.nonce)];
        let open = self.lines.reader.seal(open)?;
        let transcript = [&self.message[..], message];
        let value = self.lines.value(&self.nonce, &nonce, transcript);
        let meeting = Meeting::new(
            self.own,
            other,
            true,
            value,
            self.lines.reader,
            self.lines.display,
        );
        Ok((meeting, open))
    }
}

/// Two devices that can talk, and whose users have to decide whether they want to.
pub struct Meeting {
    own: Introduction,
    other: Introduction,
    reads: bool,
    value: u32,
    outgoing: Line,
    incoming: Line,
    confirmed: [bool; 2],
}

impl fmt::Debug for Meeting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Meeting(..)")
    }
}

impl Meeting {
    fn new(
        own: Introduction,
        other: Introduction,
        reads: bool,
        value: u32,
        outgoing: Line,
        incoming: Line,
    ) -> Meeting {
        Meeting {
            own,
            other,
            reads,
            value,
            outgoing,
            incoming,
            confirmed: [false; 2],
        }
    }

    pub fn other(&self) -> &Introduction {
        &self.other
    }

    pub fn plan(&self) -> Plan {
        plan(&self.own, &self.other, self.reads)
    }

    /// Six digits. The user has to see that both devices show the same.
    pub fn value(&self) -> String {
        format!("{:03} {:03}", self.value / 1000, self.value % 1000)
    }

    /// The user has compared the values and agrees with the plan.
    pub fn confirm(&mut self) -> Result<Vec<u8>, Broken> {
        self.confirmed[0] = true;
        self.outgoing.seal(vec![Value::text("yes")])
    }

    pub fn decline(mut self) -> Result<Vec<u8>, Broken> {
        self.refuse()
    }

    /// This device cannot do what the users agreed to.
    pub fn refuse(&mut self) -> Result<Vec<u8>, Broken> {
        self.outgoing.seal(vec![Value::text("no")])
    }

    pub fn grant(&mut self, granted: &Granted) -> Result<Vec<u8>, Broken> {
        if self.confirmed != [true; 2] {
            return Err(Broken::NotConfirmed);
        }
        let agreed = match self.plan() {
            Plan::Give(is_admin) => is_admin == granted.access.is_admin,
            Plan::Found => !granted.access.is_admin,
            _ => false,
        };
        if !agreed {
            return Err(Broken::Unexpected);
        }
        self.outgoing.seal(vec![
            Value::text("grant"),
            Value::text(&granted.origin),
            Value::bytes(granted.vault.0),
            Value::uint(granted.generation)?,
            Value::bytes(granted.admin_pub),
            Value::bytes(granted.access.secret),
            Value::Bool(granted.access.is_admin),
        ])
    }

    /// The access is stored.
    pub fn done(&mut self) -> Result<Vec<u8>, Broken> {
        self.outgoing.seal(vec![Value::text("done")])
    }

    pub fn receive(&mut self, message: &[u8]) -> Result<Message, Broken> {
        let (name, parts) = self.incoming.open(message)?;
        match (name.as_str(), &parts[..]) {
            ("yes", []) => {
                self.confirmed[1] = true;
                Ok(Message::Yes)
            }
            ("no", []) => Err(Broken::Declined),
            ("done", []) => Ok(Message::Done),
            (
                "grant",
                [
                    origin,
                    vault,
                    generation,
                    admin_pub,
                    secret,
                    Value::Bool(is_admin),
                ],
            ) => {
                if self.confirmed != [true; 2] {
                    return Err(Broken::NotConfirmed);
                }
                // Not something else than what the user agreed to. The generation may have moved
                // on since, and the vault with it.
                if self.plan() != Plan::Take(*is_admin) {
                    return Err(Broken::Unexpected);
                }
                Ok(Message::Grant(Granted {
                    origin: origin.as_text()?.to_owned(),
                    vault: VaultId(vault.as_fixed()?),
                    generation: generation.as_uint()?,
                    admin_pub: admin_pub.as_fixed()?,
                    access: Access {
                        secret: secret.as_fixed()?,
                        is_admin: *is_admin,
                    },
                }))
            }
            _ => Err(Broken::Unexpected),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, holds: Holding) -> Introduction {
        Introduction {
            app: "org.example.notes".to_owned(),
            name: name.to_owned(),
            delivery_pub: [name.len() as u8; 32],
            holds,
        }
    }

    fn held(gives: Option<bool>) -> Holding {
        Holding::Vault(Held {
            vault: VaultId([7; 16]),
            generation: 3,
            gives,
        })
    }

    fn granted(is_admin: bool) -> Granted {
        Granted {
            origin: "https://sync.example.org".to_owned(),
            vault: VaultId([7; 16]),
            generation: 3,
            admin_pub: [8; 32],
            access: Access {
                secret: [9; 32],
                is_admin,
            },
        }
    }

    fn meet(display: Introduction, reader: Introduction) -> (Meeting, Meeting) {
        let invitation = Invitation::new([1; 32], [2; 32]);
        let code = invitation.code().clone();
        let (reader, first) = Reader::new(&code, reader, [3; 32], [4; 32]).unwrap();
        let (answered, reply) = invitation.answer(&first, display, [5; 32]).unwrap();
        let (reader, open) = reader.meet(&reply).unwrap();
        (answered.meet(&open).unwrap(), reader)
    }

    #[test]
    fn access_goes_to_the_side_without_a_vault() {
        for is_admin in [false, true] {
            for display_gives in [false, true] {
                let mut sides = [
                    device("TV", Holding::Nothing),
                    device("Laptop", Holding::Nothing),
                ];
                sides[usize::from(!display_gives)].holds = held(Some(is_admin));
                let [display, reader] = sides;
                let (display, reader) = meet(display, reader);
                assert_eq!(display.value(), reader.value());
                assert_eq!(display.other().name, "Laptop");
                let (mut giver, mut taker) = if display_gives {
                    (display, reader)
                } else {
                    (reader, display)
                };
                assert_eq!(giver.plan(), Plan::Give(is_admin));
                assert_eq!(taker.plan(), Plan::Take(is_admin));
                assert_eq!(giver.grant(&granted(is_admin)), Err(Broken::NotConfirmed));
                let yes = giver.confirm().unwrap();
                assert_eq!(taker.receive(&yes), Ok(Message::Yes));
                assert_eq!(giver.grant(&granted(is_admin)), Err(Broken::NotConfirmed));
                let yes = taker.confirm().unwrap();
                assert_eq!(giver.receive(&yes), Ok(Message::Yes));
                assert_eq!(giver.grant(&granted(!is_admin)), Err(Broken::Unexpected));
                let grant = giver.grant(&granted(is_admin)).unwrap();
                let received = taker.receive(&grant);
                assert_eq!(received, Ok(Message::Grant(granted(is_admin))));
                let done = taker.done().unwrap();
                assert_eq!(giver.receive(&done), Ok(Message::Done));
            }
        }
    }

    #[test]
    fn access_is_not_taken_before_this_user_agrees() {
        let (mut giver, mut taker) = meet(
            device("a", held(Some(false))),
            device("bb", Holding::Nothing),
        );
        let yes = giver.confirm().unwrap();
        taker.receive(&yes).unwrap();
        // A changed program on the other side skips its own check.
        giver.confirmed = [true; 2];
        let grant = giver.grant(&granted(false)).unwrap();
        assert_eq!(taker.receive(&grant), Err(Broken::NotConfirmed));
    }

    #[test]
    fn combinations_that_cannot_work_are_named() {
        let (none, member, admin) = (
            device("a", Holding::Nothing),
            device("b", held(None)),
            device("c", held(Some(false))),
        );
        let elsewhere = device(
            "d",
            Holding::Vault(Held {
                vault: VaultId([6; 16]),
                generation: 3,
                gives: Some(false),
            }),
        );
        let could = device("e", Holding::Could(PERSONAL));
        let mut other_app = none.clone();
        other_app.app = "org.example.tasks".to_owned();
        assert_eq!(plan(&none, &none, true), Plan::NoVault);
        assert_eq!(plan(&none, &member, true), Plan::NoAdministrator);
        assert_eq!(plan(&member, &none, true), Plan::NoAdministrator);
        assert_eq!(plan(&member, &admin, true), Plan::SameVault);
        assert_eq!(plan(&elsewhere, &admin, true), Plan::TwoVaults);
        assert_eq!(plan(&other_app, &admin, true), Plan::DifferentApps);
        // One that manages gets the role for it, whatever the other one offers.
        let manager = Introduction {
            app: ANY.to_owned(),
            ..could.clone()
        };
        assert_eq!(plan(&manager, &admin, true), Plan::Take(true));
        assert_eq!(plan(&admin, &manager, false), Plan::Give(true));
        assert_eq!(plan(&manager, &member, true), Plan::NoAdministrator);
        assert_eq!(plan(&member, &manager, false), Plan::NoAdministrator);
        assert_eq!(plan(&manager, &could, true), Plan::NoVault);
        assert_eq!(plan(&could, &manager, false), Plan::NoVault);
        // Whoever has one does not make another.
        assert_eq!(plan(&could, &member, true), Plan::NoAdministrator);
        assert_eq!(plan(&could, &admin, true), Plan::Take(false));
        assert_eq!(plan(&admin, &could, true), Plan::Give(false));
    }

    #[test]
    fn exactly_one_of_two_new_devices_makes_the_vault() {
        let holdings = [
            Holding::Nothing,
            Holding::Could(SHARED),
            Holding::Could(PERSONAL),
        ];
        for (d, display) in holdings.into_iter().enumerate() {
            for (r, reader) in holdings.into_iter().enumerate() {
                let (display, reader) = meet(device("TV", display), device("Phone", reader));
                let plans = (display.plan(), reader.plan());
                let expected = match (d, r) {
                    (0, 0) => (Plan::NoVault, Plan::NoVault),
                    _ if d > r => (Plan::Found, Plan::Take(false)),
                    _ => (Plan::Take(false), Plan::Found),
                };
                assert_eq!(plans, expected, "{d} {r}");
            }
        }
        let could = Holding::Could(SHARED);
        let (mut taker, mut maker) = meet(device("TV", could), device("TV 2", could));
        let yes = [taker.confirm().unwrap(), maker.confirm().unwrap()];
        maker.receive(&yes[0]).unwrap();
        taker.receive(&yes[1]).unwrap();
        assert_eq!(maker.grant(&granted(true)), Err(Broken::Unexpected));
        let grant = maker.grant(&granted(false)).unwrap();
        assert_eq!(taker.receive(&grant), Ok(Message::Grant(granted(false))));
    }

    #[test]
    fn a_relay_that_only_knows_the_public_part_gets_nowhere() {
        let invitation = Invitation::new([1; 32], [2; 32]);
        let mut guess = invitation.code().clone();
        guess.0[..32].fill(0);
        let own = device("relay", Holding::Nothing);
        let (_, first) = Reader::new(&guess, own.clone(), [3; 32], [4; 32]).unwrap();
        let result = invitation.answer(&first, own, [5; 32]);
        assert!(matches!(result, Err(Broken::Forged)));
    }

    /// Someone photographed the code and controls the relay. The reader's user sees no value.
    #[test]
    fn someone_who_saw_the_code_cannot_answer_the_real_reader() {
        let invitation = Invitation::new([1; 32], [2; 32]);
        let code = invitation.code().clone();
        let (reader, _first) =
            Reader::new(&code, device("real", Holding::Nothing), [3; 32], [4; 32]).unwrap();
        let (_, forged) =
            Reader::new(&code, device("thief", Holding::Nothing), [6; 32], [7; 32]).unwrap();
        let own = device("TV", held(Some(false)));
        let (_, reply) = invitation.answer(&forged, own, [5; 32]).unwrap();
        assert!(matches!(reader.meet(&reply), Err(Broken::Forged)));
    }

    /// Someone put another code in front of the reader and talks to both. Everything they can
    /// choose, they choose before they know what it has to match.
    #[test]
    fn someone_in_the_middle_has_one_chance_in_a_million() {
        let mut matches = 0;
        for n in 0..2000_u32 {
            let fresh = |label: u8| -> [u8; 32] {
                Sha256::digest([&n.to_be_bytes()[..], &[label]].concat()).into()
            };
            let real = Invitation::new(fresh(1), fresh(2));
            let theirs = Invitation::new(fresh(3), fresh(4));
            let (tv, laptop) = (
                device("TV", Holding::Nothing),
                device("Laptop", Holding::Nothing),
            );
            let their_code = theirs.code().clone();
            let (reader, first) =
                Reader::new(&their_code, laptop.clone(), fresh(5), fresh(6)).unwrap();
            let code = real.code().clone();
            let (middle, forged) = Reader::new(&code, laptop, fresh(7), fresh(8)).unwrap();
            let (display, reply) = real.answer(&forged, tv.clone(), fresh(9)).unwrap();
            let (toward_display, open) = middle.meet(&reply).unwrap();
            let display = display.meet(&open).unwrap();
            assert_eq!(toward_display.value(), display.value());
            // They know the display's value now, and have to answer without the reader's nonce.
            let (_, answer) = theirs.answer(&first, tv, fresh(10)).unwrap();
            let (reader, _) = reader.meet(&answer).unwrap();
            matches += u32::from(reader.value() == display.value());
        }
        assert!(matches <= 1, "{matches} of 2000");
    }

    #[test]
    fn a_nonce_other_than_the_promised_one_is_refused() {
        let invitation = Invitation::new([1; 32], [2; 32]);
        let code = invitation.code().clone();
        let own = device("a", Holding::Nothing);
        let (mut reader, first) = Reader::new(&code, own.clone(), [3; 32], [4; 32]).unwrap();
        let (answered, reply) = invitation.answer(&first, own, [5; 32]).unwrap();
        reader.nonce = [6; 32];
        let (_, open) = reader.meet(&reply).unwrap();
        assert!(matches!(answered.meet(&open), Err(Broken::Forged)));
    }

    #[test]
    fn altered_repeated_and_swapped_messages_are_refused() {
        let (mut a, mut b) = meet(
            device("a", held(Some(false))),
            device("bb", Holding::Nothing),
        );
        let yes = a.confirm().unwrap();
        for n in 0..yes.len() {
            let mut altered = yes.clone();
            altered[n] ^= 1;
            b.incoming.count = 1;
            assert_eq!(b.receive(&altered), Err(Broken::Forged));
        }
        b.incoming.count = 1;
        assert_eq!(b.receive(&yes), Ok(Message::Yes));
        assert_eq!(b.receive(&yes), Err(Broken::Forged), "repeated");
        assert_eq!(a.receive(&yes), Err(Broken::Forged), "sent back");
        let no = b.decline().unwrap();
        let mut a = Meeting {
            incoming: Line {
                key: a.incoming.key,
                count: 2,
            },
            ..a
        };
        assert_eq!(a.receive(&no), Err(Broken::Declined));
    }

    fn typed(shown: &Digits, typed: &Digits) -> Result<(Meeting, Meeting), Broken> {
        let invitation = Invitation::new([1; 32], [2; 32]).with_digits(shown.clone());
        let (reader, point) = DigitReader::new(typed, &[3; 48]);
        assert!(invitation.was_typed(&point));
        let (display, answer) = invitation.exchange(&point, &[4; 48])?;
        let (reader, proof) = reader.prove(&answer)?;
        let (display, proof) = display.check(&proof)?;
        let reader = reader.check(&proof)?;
        let (reader, hello) = reader.introduce(device("Laptop", Holding::Nothing), [5; 32])?;
        let own = device("TV", held(Some(false)));
        let (display, reply) = display.answer(&hello, own, [6; 32])?;
        let (reader, open) = reader.meet(&reply)?;
        Ok((display.meet(&open)?, reader))
    }

    #[test]
    fn digits_connect_like_a_code() {
        let digits = Digits::new("0007", 42_u64.to_be_bytes()).unwrap();
        assert_eq!(*digits.grouped(), "000-700-042");
        assert_eq!(digits.locator(), "0007");
        for text in ["000-700-042", "000700042", " 0007 00042 "] {
            assert_eq!(Digits::parse(text), Some(digits.clone()));
        }
        let (display, reader) = typed(&digits, &digits).unwrap();
        assert_eq!(display.value(), reader.value());
        assert_eq!(
            (display.plan(), reader.plan()),
            (Plan::Give(false), Plan::Take(false))
        );
        assert_eq!(reader.other().name, "TV");
    }

    #[test]
    fn wrong_digits_are_noticed_at_once() {
        let shown = Digits::parse("000-000-000").unwrap();
        for wrong in [
            "000-000-001",
            "000-010-000",
            "0000-0000",
            "00000-00000",
            "100-000-000",
        ] {
            let result = typed(&shown, &Digits::parse(wrong).unwrap());
            assert!(matches!(result, Err(Broken::WrongDigits)), "{wrong}");
        }
    }

    #[test]
    fn text_that_is_not_digits_is_refused() {
        for text in [
            "",
            "12345",
            "12-12345",
            "123456-12345",
            "123-456-78a",
            "123-456-78\u{0665}",
            "+23456789",
            "123.456.789",
        ] {
            assert_eq!(Digits::parse(text), None, "{text}");
        }
        assert!(Digits::new("12", [0; 8]).is_none());
        assert!(Digits::new("12a", [0; 8]).is_none());
    }

    /// Someone in the middle guessed the digits, which one in 100,000 does. The value still tells.
    #[test]
    fn someone_who_guessed_the_digits_still_shows_another_value() {
        let digits = Digits::parse("123-456-789").unwrap();
        let run = |random: [u8; 48], nonce: [u8; 32]| {
            let invitation = Invitation::new([1; 32], [2; 32]).with_digits(digits.clone());
            let (reader, point) = DigitReader::new(&digits, &random);
            let (display, answer) = invitation.exchange(&point, &[4; 48]).unwrap();
            let (reader, proof) = reader.prove(&answer).unwrap();
            let (display, proof) = display.check(&proof).unwrap();
            let reader = reader.check(&proof).unwrap();
            let (reader, hello) = reader
                .introduce(device("a", Holding::Nothing), nonce)
                .unwrap();
            let (display, reply) = display
                .answer(&hello, device("b", Holding::Nothing), [6; 32])
                .unwrap();
            let (reader, open) = reader.meet(&reply).unwrap();
            assert_eq!(display.meet(&open).unwrap().value(), reader.value());
            reader.value()
        };
        assert_ne!(run([7; 48], [5; 32]), run([8; 48], [5; 32]));
    }

    #[test]
    fn a_message_of_the_other_way_is_refused() {
        let digits = Digits::parse("123-456-789").unwrap();
        let (_, point) = DigitReader::new(&digits, &[3; 48]);
        let plain = Invitation::new([1; 32], [2; 32]);
        assert!(!plain.was_typed(&point), "it shows no digits");
        assert!(plain.exchange(&point, &[4; 48]).is_err());
        let both = || Invitation::new([1; 32], [2; 32]).with_digits(digits.clone());
        let own = || device("a", Holding::Nothing);
        assert!(both().answer(&point, own(), [5; 32]).is_err());
        let shortest = Introduction {
            app: String::new(),
            name: String::new(),
            ..own()
        };
        let code = both().code().clone();
        let (_, hello) = Reader::new(&code, shortest, [3; 32], [4; 32]).unwrap();
        assert!(hello.len() > POINT && !both().was_typed(&hello));
        assert!(both().answer(&hello, own(), [5; 32]).is_ok());
    }

    /// RFC 9180, appendix A.2.2.
    #[test]
    fn the_example_in_the_rfc() {
        let hex = |text: &str| -> Vec<u8> {
            (0..text.len() / 2)
                .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
                .collect()
        };
        let array = |text: &str| -> [u8; 32] { hex(text).try_into().unwrap() };
        let psk = hex("0247fd33b913760fa1fa51e1892d9f307fbe65eb171e8132c2af18555a738b82");
        let psk_id = hex("456e6e796e20447572696e206172616e204d6f726961");
        let bundle = PskBundle::new(&psk, &psk_id).unwrap();
        let public = array("13640af826b722fc04feaa4de2f28fbd5ecc03623b317834e7ff4120dbe73062");
        let secret = array("77d114e0212be51cb1d76fa99dd41cfd4d0166b08caa09074430a6c59ef17879");
        let info = hex("4f6465206f6e2061204772656369616e2055726e");
        let random = array("35706a0b09fb26fb45c39c2f5079c709c7cf98e43afa973f14d88ece7e29c2e3");
        let (enc, sender) =
            hpke::setup_sender_with_rng::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
                &OpModeS::Psk(bundle),
                &Public::from_bytes(&public).unwrap(),
                &info,
                &mut Supplied::new(random),
            )
            .unwrap();
        let expected = "2261299c3f40a9afc133b969a97f05e95be2c514e54f3de26cbe5644ac735b04";
        assert_eq!(enc.to_bytes().as_slice(), hex(expected));
        let receiver = hpke::setup_receiver::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
            &OpModeR::Psk(bundle),
            &DeliveryKey::new(secret).private(),
            &enc,
            &info,
        )
        .unwrap();
        let expected = "ad40e3ae14f21c99bfdebc20ae14ab86f4ca2dc9a4799d200f43a25f99fa78ae";
        let mut exported = [0; 32];
        sender.export(b"TestContext", &mut exported).unwrap();
        assert_eq!(exported.as_slice(), hex(expected));
        receiver.export(b"TestContext", &mut exported).unwrap();
        assert_eq!(exported.as_slice(), hex(expected));
    }
}
