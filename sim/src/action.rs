use std::fmt;
use std::str::FromStr;

/// One step of a schedule. Devices, records and values are small numbers, taken modulo what
/// exists. An action that does not apply right now does nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Advances the device's exchange by one stage: send, arrive at the service, read the reply.
    Go(u8),
    /// The request or reply in flight is lost.
    Lose(u8),
    /// The network keeps a copy of the request in flight, to deliver at some later point.
    Copy(u8),
    /// The oldest kept copy arrives. Nobody reads its reply.
    ArriveLate,
    /// The process dies: whatever was in flight and the verified time are gone.
    Crash(u8),
    Put(u8, u8, u8, u8),
    Patch(u8, u8, u8, u8),
    Clear(u8, u8, u8),
    Delete(u8, u8),
    Recreate(u8, u8, u8, u8),
    /// Publishes a snapshot of the confirmed state.
    Compact(u8),
    /// The administrator `0` decides to remove device `1`.
    Remove(u8, u8),
    /// Seconds pass.
    Tick(u16),
    /// The wall clock is set wrong (1970, 2099, slightly off) or right, losing the verified time.
    Clock(u8, u8),
    /// The device starts, or stops, ignoring clock discipline: it stamps two hours ahead.
    Rogue(u8),
    Backup,
    Restore,
    /// Local backup of one device, and going back to it.
    SaveLocal(u8),
    LoadLocal(u8),
}

macro_rules! text {
    ($($name:literal $variant:ident ( $($field:ident)* );)*) => {
        impl fmt::Display for Action {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    $(text!(@pat $variant $($field)*) => {
                        f.write_str($name)?;
                        $(write!(f, " {}", $field)?;)*
                        Ok(())
                    })*
                }
            }
        }

        impl FromStr for Action {
            type Err = String;
            fn from_str(line: &str) -> Result<Action, String> {
                let mut words = line.split_whitespace();
                let name = words.next().ok_or("empty line")?;
                let action = match name {
                    $($name => {
                        $(let $field = words
                            .next()
                            .and_then(|w| w.parse().ok())
                            .ok_or_else(|| format!("bad argument in {line:?}"))?;)*
                        text!(@pat $variant $($field)*)
                    })*
                    _ => return Err(format!("unknown action {name:?}")),
                };
                match words.next() {
                    None => Ok(action),
                    Some(_) => Err(format!("too many arguments in {line:?}")),
                }
            }
        }
    };
    (@pat $variant:ident) => { Action::$variant };
    (@pat $variant:ident $($field:ident)+) => { Action::$variant($($field),+) };
}

text! {
    "go" Go(d);
    "lose" Lose(d);
    "copy" Copy(d);
    "arrive-late" ArriveLate();
    "crash" Crash(d);
    "put" Put(d r f v);
    "patch" Patch(d r f v);
    "clear" Clear(d r f);
    "delete" Delete(d r);
    "recreate" Recreate(d r f v);
    "compact" Compact(d);
    "remove" Remove(d t);
    "tick" Tick(s);
    "clock" Clock(d k);
    "rogue" Rogue(d);
    "backup" Backup();
    "restore" Restore();
    "save-local" SaveLocal(d);
    "load-local" LoadLocal(d);
}
