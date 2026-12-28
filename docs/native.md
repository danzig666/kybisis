# Using Kybisis in a native app

> Experimental. Nothing is published yet, and stored data may become unreadable with any change of the
> protocol. There are no bindings for Swift yet.

| From | Use |
|---|---|
| Rust | [`crates/client`](../crates/client), with `App` as the entrance |
| Kotlin, on Android | [The library in `android`](#kotlin-on-android). Not tried on a device yet. |
| C, C++ and languages that can call C | [`kybisis.h`](../crates/ffi/include/kybisis.h) and the library that `cargo build --release -p kybisis-ffi` makes, shared or static |

All do the same. An app opens a file, reads and edits records at once, and tells the user what is going
on. A thread of the library sends and receives. [What to know](apps.md#what-to-know) about records is the
same as in TypeScript.

## Rust

```toml
[dependencies]
kybisis-client = { git = "https://github.com/danzig666/kybisis", rev = "<a commit>", default-features = false, features = ["ureq"] }
```

```rust
use std::collections::BTreeMap;
use kybisis_client::{App, Options, Step, Value};

let mut options = Options::new(data_dir.join("sync.db"), "org.example.films");
options.device_name = "Living room TV".into();
options.relay = Some("https://sync.example.org".into()); // the server that helps with codes
options.is_shared = true;                                // anyone in the room can use it
let app = App::open(options, move || wake_up_the_screen())?;

let fields = BTreeMap::from([("title".to_owned(), Value::text("Ran"))]);
app.put("films", "tt0089881", fields)?;                  // stored on this device when this returns
for (id, film) in app.list("films").iter() {
    draw(id, film.fields.get("title"));
}
```

| Feature | What it adds |
|---|---|
| `ureq` | The built-in network stack. Without it, the app sets `Options::transport`. |
| `archive` | Exported files. Brings about 70 crates. |
| `cli` | The command line program |

## C

```c
KybApp *app;
KybOptions options = {0};
options.size = sizeof options;
options.path = text("/data/films/sync.db");
options.app = text("org.example.films");
options.device_name = text("Living room TV");
options.relay = text("https://sync.example.org");
options.is_shared = true;
options.changed = wake_up_the_screen;
if (kyb_open(&options, &app) != KYB_OK) { /* kyb_message() tells why */ }

KybFields *fields = kyb_fields_new();
KybBatch *batch = kyb_batch_new();
kyb_fields_text(fields, text("title"), text("Ran"));
kyb_batch_put(batch, text("films"), text("tt0089881"), fields);
KybCode stored = kyb_commit(app, batch);
kyb_batch_free(batch);
kyb_fields_free(fields);

KybList *films = kyb_list(app, text("films"));
for (size_t n = 0; n < kyb_list_count(films); n++) {
  KybText title;
  if (kyb_list_text(films, n, text("title"), &title)) draw(title.data, title.length);
}
kyb_list_free(films);
```

`text` makes a `KybText` from a string, see [the example](../crates/ffi/tests/app.c), which connects two
apps with digits. The rules for memory and threads are at the top of the header.

The library has all of it by default. `--no-default-features` leaves out the network stack and exported files.

## Kotlin, on Android

Needs Android 8 or newer. Nothing is published, so an app takes [`android`](../android) into its own build.
`sh android/native.sh` first makes the Rust library and its Kotlin code, with the NDK and Rust.

```kotlin
class FilmsApp : Application() {
    override fun onCreate() {
        super.onCreate()
        // Here, because Android also starts the app to sync in the background.
        Sync.start(this, app = "org.example.films", relay = "https://sync.example.org")
    }
}

@Composable
fun Films(sync: Sync) {
    val changes by sync.changes.collectAsState()
    val films = remember(changes) { sync.kybisis.list("films") }
    for (film in films) Text((film.fields["title"] as? Value.Text)?.value.orEmpty())
}

// Stored on this device when this returns. Several edits are stored together, or not at all.
sync.kybisis.edit(listOf(Edit.Put("films", "tt0089881", mapOf("title" to Value.Text("Ran")))))
```

`SyncPanel(sync)` from the module `panel` is the finished screen in Compose: connecting by camera, link or
digits, devices, the access code and earlier versions. On a television it works with arrow keys. The app
in [`android/sample`](../android/sample) shows all of it.

- The file is where the phone's own backups do not look. A copy of it on another phone would be a second
  device with the same identity. For a new phone, connect it, or use the access code.
- While nobody looks at the app, Android starts it about once an hour to sync, and soon after an edit that could
  not be sent. When exactly is up to Android.
- The file has the vault's keys, and only Android's separation of apps protects them. They are not in the
  Android Keystore yet.
- An app with `minifyEnabled` needs no rules of its own.

## One app for all of them

[`android/manager`](../android/manager) manages the devices of several apps in one place, also on several servers.
Nobody needs it, because every app has the same screen for itself.

To add an app, open its sync settings on a device that manages others, choose to connect a device, and scan the
code with the manager. That says where the server is and which app it is. The phone then is one of the app's devices, with a
key of its own, and can add and remove others. It never has the server's password.

- It shows an app's access code if it made that itself. No device tells others the code: if there is one that it
  cannot show, look on the device that made it, or replace it.
- It has a copy of everything the app syncs, which can include logins. So lock the phone, and remove it from the other
  devices if it is lost.
- It syncs while it is open, and not in the background.
- It does not manage the server itself: allowances and other people's vaults are for the
  [command line](server.md).
- An app can only let it in if it was built with a version of Kybisis that knows about managers. Others say that the other device
  uses a different app.
- Any other program can do the same: open it with `*` as the app, and it takes the name of the app that lets it in.

A release has the manager only if the repository has the secrets `KYBISIS_ANDROID_KEYSTORE`, a PKCS #12 file in Base64 whose key is
called `kybisis`, and `KYBISIS_ANDROID_PASSWORD`. Android installs a newer version over an older one only if both have the
same key. Keep a copy of it: without the key, everybody has to install the app anew and add their apps again.

## Drawing

`changed` is called from any thread, also in the middle of an app's own call. It should do nothing but
wake up whoever draws. That one then reads the content and the status. A program with a loop of its own can
leave `changed` out and compare `version` instead.

What an app has read stays as it is while it draws. Changes are in the next list.

## Connecting

On Android there is [a finished screen](#kotlin-on-android). Other native apps draw the steps themselves:

| Step | Show |
|---|---|
| Code | The QR code and the digits, and a field for the digits or link of the other device. Why the last attempt ended, if it did. |
| Confirm | `value` in large type, the other device's name, and whether both values are the same. If this device is let in and has records of its own: add them or replace them. |
| Waiting | `value` still, because the other user may not have compared it yet |
| Copying | The progress from the status |
| Done | How many records there are |
| Restored | That the service was restored from a backup, and whether to use it |
| Failed | What went wrong, and a way to try again |

The user has to compare the values. An app must not confirm by itself.

If both devices have a vault already, connecting them fails with `TwoVaults`. One of them can leave its own with
`disconnect` and then connect: what it has becomes part of the other vault, and the vault it left stays as it is for
its other devices. Ask before that. If both have a record with the same ID, each field keeps its later value.
Deletions do not come along, except when a device comes back to the vault it left. A record that was deleted in the
other vault stays deleted there.

An app on a television needs no keyboard: it shows the code, and the phone or computer enters it. Between two
televisions, one shows digits and the other one enters them with the remote control.

Before the first step, ask whether another device is connected already. Only the user knows that:

- If so, call `start`, which shows the code.
- If not, call `create`. It makes a vault at the server from the options, and ends with Done. The app then says
  that other devices can connect now.

Most servers want their password or a setup link from the first device. If the app has the password in its options,
`create` uses it by itself. Otherwise it goes to the code step with the trouble `NeedsLink` and without a code. Ask
for either one there, and pass it to `enter`. `WrongPassword` means the same step again.

Whoever has an app can find a password in it. So [that](apps.md#the-password) only keeps out those who do not have it.

## Recently changed

```rust
for step in app.recent(30)? {                            // the newest first
    draw_step(step.at_ms, step.is_replaced, &step.changes);
}
app.undo(None)?;                                         // the newest edit
app.undo(Some(step.id))?;                                // or one step from the list
```

In C these are `kyb_recent` and `kyb_undo`.

- A batch is one step. Undo takes back all of it or nothing, and only the fields that it changed.
- `is_replaced` means that edits from here lost against those of another device. Undo brings them back.
- Undo is a new edit. It reaches the other devices and can be taken back too.
- A changed field cannot be taken back while its record is deleted. Undo then fails and changes nothing.
- The list belongs to the device. It has up to 100 steps and 128 KB. After a step that is larger than that, such as
  a big import, it is empty. The restore points still have what was there before.

## Earlier times

A device remembers what its content was. Before the first change in an hour, wherever that comes from, and
before connecting, importing and restoring, it makes a restore point. An app needs to do nothing for that.

```rust
for point in app.points()? {                             // the newest first
    draw_time(point.at_ms, point.why);
}
let all = app.differences(point.id)?;                    // each record as it was then and as it is now
let chosen = all.into_iter().filter(is_wanted).map(|d| d.key).collect();
app.restore(point.id, &chosen)?;
```

In C these are `kyb_points`, `kyb_differences` and `kyb_restore`.

- Show what would change, and let the user choose. A restore also deletes what was added since. An app
  may have records for which that is not what people expect. A login is an example: without its record a
  device may be signed out.
- A restore is a new edit. It reaches the other devices, and what others change in other fields meanwhile
  stays. It makes a restore point first, so it can be taken back.
- Points belong to the device. A new device begins without any, and one that is reinstalled does too.
- All points of the last day stay, and of each day before that the first one and those before something
  large. The oldest go when there are more than 60, or when they take more than 16 MB. Only what changed
  takes space.
- They hold what was deleted, also passwords and the like. `forget_points` deletes them.

## Exported files

An app can write everything to an encrypted file, for example before a phone is given away. That needs no server
and no other device, also not to read it again.

```rust
let passphrase = app.export(&path)?;                     // show it once, it is kept nowhere
let archive = kybisis_client::read_archive(&path, &typed)?;
let import = app.preview_import(&archive)?;              // what is missing here, and what is different
app.import(&archive, false)?;                            // true: the file's values replace those here
```

In C these are `kyb_export`, `kyb_preview_import` and `kyb_import`, in Kotlin `exportFile`, `previewImport` and
`importFile`. They take a path. The finished Android screen offers both, except on
televisions. An app with a screen of its own writes to its cache directory, copies the file to where the user wants it,
and deletes the first one.

- An import never deletes anything. It makes a restore point first.
- The file is in the [age](https://age-encryption.org) format, so that program can open it too.

## What waits

Reading, editing and every step of connecting return at once, also while the library waits for an answer
from the server. An edit waits for the disk.

`sync`, `remove_device`, `new_recovery_sheet`, `remove_recovery_sheet`, `confirm_restored`, `usage` and
`move_to` with its companions wait for the network. Call them from a thread that does not draw. `disconnect` may wait for a request that is on its way.
Closing the app does not wait for the network, and ends these calls. In C, a program whose other
threads may be in such a call uses `kyb_close`, waits for the threads, and then `kyb_app_free`.

Call `set_visible(false)` when the app goes to the background, and `true` when it is back: then it looks for
changes at once. It also looks when it opens, whenever it changes something, and about once an hour.

With `is_live` in the options, changes from other devices arrive within a second while the app is visible. For that,
a request is open all the time. [When to use it](apps.md#live-or-not).

## The access code

`recovery_sheet` gives the present code, so that the user can see it whenever they want. It is `None` if there is
none, or if another device made it: devices never tell each other the code. `has_recovery_sheet` tells the two apart.
`new_recovery_sheet` makes one, and an earlier one stops working. So ask first if there is one, and offer it only for
when somebody else may know the code. In C these are `kyb_recovery_sheet`, the field
`has_recovery_sheet` of the status and `kyb_new_recovery_sheet`, in Kotlin `recoverySheet()` and so on.

## Moving to another server

`move_to` takes a setup link of another server and brings the vault there. The other devices follow by
themselves, and their state is `Moving` as long as changes have to wait. If it fails half-way, the device that
began goes on by itself when the vault takes no more changes, or with `resume_move`. `cancel_move` gives it up.
Offer a new access code afterwards: the old one leads to the old server. In C these are `kyb_move_to`,
`kyb_resume_move` and `kyb_cancel_move`. What it means for users is in [Running a
server](server.md#moving-to-another-server).

## The app's own network stack

Give the library a transport if the app has one already, needs a proxy, or cannot use ureq. It sends
one request and returns the answer. It has to check certificates, must not follow redirects, must send the
address exactly as given, and must not give up before 60 seconds.

In C, `send` gets a request and may answer it later from any thread, exactly once. `release` tells when
no more will come. That can be a little after `kyb_app_free`, because requests that are open then still
have to be answered.

## Televisions and other small Linux devices

With `cargo-zigbuild`, the library for a television can be built on any computer. The number is the glibc
of the oldest device:

```sh
cargo zigbuild --release -p kybisis-ffi --target armv7-unknown-linux-gnueabi.2.24
```

Without debug information it has 5.7 MB, 2.9 MB compressed, with SQLite, TLS and the network stack in it.
It has not run on a television yet.

The file belongs into the app's own data folder, and with it the files next to it that end in `-wal` and
`-shm`. It contains the vault's keys. On devices where every app can read every file, other apps can read
the content.
