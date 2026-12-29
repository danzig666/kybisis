/* Kybisis for apps in C, and in languages that can call C.
 *
 * Everything works at once and without a network. Connecting to other devices is up to the user, and
 * what is here already goes along. docs/native.md explains how an app uses this.
 *
 * Rules for all functions:
 *
 * - They can be called from any thread. Changing or freeing an object needs it alone: no other call
 *   with the same object may be going on.
 * - What a function named `..._free` takes was made by this library, and goes away with that call.
 *   NULL is allowed there. Objects can be freed in any order.
 * - Text is UTF-8 with a length and without a zero at the end. Text from this library stays valid as
 *   long as the object it came from. Text for this library is only used during the call.
 * - Functions that return a `KybCode` leave a message for programmers in `kyb_message`.
 * - Structures that begin with `size` have to say there how large they are: `sizeof` the structure.
 * - Calls that wait for the network say so. They do not belong on a thread that draws.
 */
#ifndef KYBISIS_H
#define KYBISIS_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Changes when something here changes in a way that existing programs notice. */
#define KYB_ABI 1
uint32_t kyb_abi(void);

typedef struct KybText {
  const char *data;
  size_t length;
} KybText;

typedef struct KybBytes {
  const uint8_t *data;
  size_t length;
} KybBytes;

typedef enum KybCode {
  KYB_OK = 0,
  /* Something passed to this function makes no sense. */
  KYB_INVALID = 1,
  /* The service or the relay cannot be reached. */
  KYB_OFFLINE = 2,
  /* The service does not want this. */
  KYB_REFUSED = 3,
  /* What the service sent, or what is stored here, cannot be trusted. */
  KYB_DAMAGED = 4,
  /* The device cannot store it, or the app is not in the right state for it. */
  KYB_LOCAL = 5,
  /* An edit that is not possible, such as changing a record that does not exist. */
  KYB_EDIT = 6,
  /* The app is closed. */
  KYB_CLOSED = 7,
  /* A fault in this library. */
  KYB_FAULT = 8
} KybCode;

/* About the last function that returned something else than KYB_OK on this thread. Valid until the
 * next call on this thread. */
KybText kyb_message(void);

/* Network ------------------------------------------------------------------------------------- */

/* A request that the app's network stack has to send. */
typedef struct KybRequest KybRequest;

typedef struct KybHeader {
  KybText name;
  KybText value;
} KybHeader;

/* The app's own network stack. It has to
 *
 * - check the service's certificate, because the service's time is believed,
 * - not follow redirects,
 * - send the address exactly as given, because it is signed,
 * - give up at some point, but not before 60 seconds: the service holds some answers back until
 *   there is news.
 */
typedef struct KybTransport {
  size_t size;
  void *context;
  /* Begins to send a request. It has to be answered exactly once, now or later and from any thread,
   * with `kyb_request_answer` or `kyb_request_fail`. Several can be on their way. Called from
   * threads of this library. */
  void (*send)(void *context, KybRequest *request);
  /* Nothing will be sent any more, and `context` can go away. This comes exactly once if `kyb_open`
   * returned KYB_OK, and never otherwise. It may come after `kyb_app_free`, because that does not wait
   * for requests: they still have to be answered. Can be NULL. */
  void (*release)(void *context);
} KybTransport;

KybText kyb_request_method(const KybRequest *request);
KybText kyb_request_url(const KybRequest *request);
size_t kyb_request_header_count(const KybRequest *request);
KybHeader kyb_request_header(const KybRequest *request, size_t index);
KybBytes kyb_request_body(const KybRequest *request);
/* Any status is an answer. The request goes away with these calls. */
void kyb_request_answer(KybRequest *request, uint16_t status, const KybHeader *headers,
                        size_t header_count, KybBytes body);
void kyb_request_fail(KybRequest *request, KybText why);

/* The app ------------------------------------------------------------------------------------- */

typedef struct KybApp KybApp;

typedef struct KybOptions {
  size_t size;
  /* The local copy, created if there is none. It contains the keys of the vault, so it belongs
   * where other programs and users cannot read it. */
  KybText path;
  /* The app's name for itself in reverse domain style. It must never change. */
  KybText app;
  /* What other devices call this one. */
  KybText device_name;
  /* Where codes for connecting are exchanged, such as https://sync.example.org. Can be empty. */
  KybText relay;
  /* Whether anyone in the room can use this device, such as a television. */
  bool is_shared;
  /* Whether changes from other devices arrive within a second while the app is visible. A request
   * then stays open all the time. Otherwise the app looks when it opens, becomes visible or changes
   * something, and about once an hour. */
  bool is_live;
  /* Called when there is something new to see, from any thread and also during calls to this
   * library. It should only wake up whoever draws, and must not close the app. Can be NULL. */
  void (*changed)(void *context);
  void *changed_context;
  /* NULL for the one of this library. */
  const KybTransport *transport;
  /* The password of the service, if the app knows it. Then the user of the first device is not asked.
   * Whoever has the app can find it there, so it only keeps out those who do not. Can be empty. */
  KybText password;
} KybOptions;

/* Opens what is stored on this device. It does not wait for the network. */
KybCode kyb_open(const KybOptions *options, KybApp **app);
/* Ends the synchronization. Calls that wait, on other threads, return: those for the network with
 * KYB_CLOSED. `changed` is not called any more afterwards. What was read can still be read, but not
 * edited. */
void kyb_close(const KybApp *app);
/* Closes the app if it is still open, and frees it. Before this, threads that use the app have to be
 * done with it, for which `kyb_close` helps. */
void kyb_app_free(KybApp *app);

/* Rises when there is something new to see, in the content or in the status. */
uint64_t kyb_version(const KybApp *app);
/* Waits until the version is not `seen` any more, for so many milliseconds at most. */
uint64_t kyb_wait(const KybApp *app, uint64_t seen, uint32_t milliseconds);

typedef enum KybState {
  /* Not connected to other devices. */
  KYB_STATE_LOCAL = 0,
  KYB_STATE_SYNCING = 1,
  KYB_STATE_CURRENT = 2,
  KYB_STATE_OFFLINE = 3,
  /* There is a network, but the service does not answer. */
  KYB_STATE_UNAVAILABLE = 4,
  /* This device's date is wrong, so that no secure connection is possible. */
  KYB_STATE_CLOCK = 5,
  /* The vault is full. Edits stay here. */
  KYB_STATE_FULL = 6,
  /* The service was restored from a backup, or lost the vault. An administrator has to confirm. */
  KYB_STATE_RESTORED = 7,
  KYB_STATE_REMOVED = 8,
  /* The device cannot store anything more. */
  KYB_STATE_STORAGE = 9,
  /* Something is wrong that waiting does not resolve. */
  KYB_STATE_FAILING = 10,
  /* The vault is moving to another service. Edits stay here until it has arrived. */
  KYB_STATE_MOVING = 11
} KybState;

typedef struct KybStatus {
  size_t size;
  KybState state;
  bool is_connected;
  bool is_admin;
  bool has_recovery_sheet;
  /* Edits that are stored here and not known to be at the service. */
  uint64_t pending;
  /* When this device last had everything, by its own clock, in milliseconds since 1970. 0: never. */
  uint64_t synced_ms;
  /* Parts of the first copy that have arrived. `progress_of` is 0 if there is none under way. */
  uint32_t progress_done;
  uint32_t progress_of;
} KybStatus;

KybCode kyb_status(const KybApp *app, KybStatus *status);

/* Whether someone may be looking. Only then a request stays open to wait for news. At first it is
 * so. */
void kyb_set_visible(const KybApp *app, bool visible);
/* Whether there is a network, if the app knows that. At first it is so. */
void kyb_set_online(const KybApp *app, bool online);

/* Reading ------------------------------------------------------------------------------------- */

/* The records of one collection at one moment, in the order of their IDs. */
typedef struct KybList KybList;

KybList *kyb_list(const KybApp *app, KybText collection);
void kyb_list_free(KybList *list);
size_t kyb_list_count(const KybList *list);
KybText kyb_list_id(const KybList *list, size_t index);
/* False if there is no such record. */
bool kyb_list_find(const KybList *list, KybText id, size_t *index);

typedef enum KybKind {
  KYB_KIND_ABSENT = 0,
  KYB_KIND_NULL = 1,
  KYB_KIND_BOOL = 2,
  KYB_KIND_INTEGER = 3,
  /* With a fraction. */
  KYB_KIND_NUMBER = 4,
  KYB_KIND_BYTES = 5,
  KYB_KIND_TEXT = 6,
  /* Only in `kyb_list_cbor`. */
  KYB_KIND_ARRAY = 7,
  KYB_KIND_MAP = 8
} KybKind;

size_t kyb_list_field_count(const KybList *list, size_t index);
KybText kyb_list_field_name(const KybList *list, size_t index, size_t field);
KybKind kyb_list_kind(const KybList *list, size_t index, KybText field);
/* These return false if the field is something else. Every number is a `double` too. */
bool kyb_list_text(const KybList *list, size_t index, KybText field, KybText *value);
bool kyb_list_bytes(const KybList *list, size_t index, KybText field, KybBytes *value);
bool kyb_list_integer(const KybList *list, size_t index, KybText field, int64_t *value);
bool kyb_list_number(const KybList *list, size_t index, KybText field, double *value);
bool kyb_list_bool(const KybList *list, size_t index, KybText field, bool *value);
/* All fields as a map in CBOR (RFC 8949). */
typedef struct KybBuffer KybBuffer;
KybBuffer *kyb_list_cbor(const KybList *list, size_t index);
KybBytes kyb_buffer_bytes(const KybBuffer *buffer);
void kyb_buffer_free(KybBuffer *buffer);

/* Editing ------------------------------------------------------------------------------------- */

/* Fields for an edit. Setting one again replaces it. */
typedef struct KybFields KybFields;

KybFields *kyb_fields_new(void);
void kyb_fields_free(KybFields *fields);
KybCode kyb_fields_null(KybFields *fields, KybText name);
KybCode kyb_fields_bool(KybFields *fields, KybText name, bool value);
/* Between -(2^53 - 1) and 2^53 - 1, which all languages can represent. */
KybCode kyb_fields_integer(KybFields *fields, KybText name, int64_t value);
/* Finite. */
KybCode kyb_fields_number(KybFields *fields, KybText name, double value);
KybCode kyb_fields_text(KybFields *fields, KybText name, KybText value);
KybCode kyb_fields_bytes(KybFields *fields, KybText name, KybBytes value);
/* Any value in the deterministic form of CBOR. */
KybCode kyb_fields_cbor(KybFields *fields, KybText name, KybBytes value);

/* Edits that are stored together, or not at all. What they are about is copied. */
typedef struct KybBatch KybBatch;

KybBatch *kyb_batch_new(void);
void kyb_batch_free(KybBatch *batch);
/* Creates a record, changes the named fields, or brings a deleted record back. */
KybCode kyb_batch_put(KybBatch *batch, KybText collection, KybText id, const KybFields *fields);
/* Changes the named fields. The record must exist. */
KybCode kyb_batch_patch(KybBatch *batch, KybText collection, KybText id, const KybFields *fields);
/* Brings a deleted record back. */
KybCode kyb_batch_recreate(KybBatch *batch, KybText collection, KybText id,
                           const KybFields *fields);
/* Removes one field. The record must exist. */
KybCode kyb_batch_clear_field(KybBatch *batch, KybText collection, KybText id, KybText field);
/* The record must exist. */
KybCode kyb_batch_delete(KybBatch *batch, KybText collection, KybText id);
/* Stores the edits on this device. The batch is empty afterwards, also if this fails. */
KybCode kyb_commit(const KybApp *app, KybBatch *batch);

/* Recently changed ---------------------------------------------------------------------------- */

/* Edits that were made in one step on this device, or that lost together against others'. */
typedef struct KybChange {
  int64_t id;
  /* By this device's clock, in milliseconds since 1970. */
  uint64_t at_ms;
  /* Edits from here were replaced by those of another device. Otherwise they were made here. */
  bool is_replaced;
  /* How many records it changed. 0 if that was too large to keep. Then it cannot be undone, but a restore
   * point from before it can bring back what was there. */
  size_t records;
} KybChange;

/* The last steps, the newest first and at most `limit`. The library keeps up to 100 of them. */
typedef struct KybRecent KybRecent;
KybCode kyb_recent(const KybApp *app, size_t limit, KybRecent **recent);
void kyb_recent_free(KybRecent *recent);
size_t kyb_recent_count(const KybRecent *recent);
KybChange kyb_recent_get(const KybRecent *recent, size_t index);
KybText kyb_recent_collection(const KybRecent *recent, size_t index, size_t record);
KybText kyb_recent_id(const KybRecent *recent, size_t index, size_t record);
/* The record before or after the step. A list with one record, or without any if there was no such record.
 * If it was there before and after, it only has the fields that are different. */
KybList *kyb_recent_record(const KybRecent *recent, size_t index, size_t record, bool before);

/* Takes back the step with this `id`, or the newest edit if it is 0. This is a new edit like any other,
 * so it can be taken back too. */
KybCode kyb_undo(const KybApp *app, int64_t id);

/* Earlier times ------------------------------------------------------------------------------- */

typedef enum KybWhy {
  /* The first change in an hour, here or from another device. */
  KYB_WHY_CHANGE = 0,
  /* Connecting, which may have replaced everything. */
  KYB_WHY_CONNECT = 1,
  KYB_WHY_IMPORT = 2,
  KYB_WHY_RESTORE = 3
} KybWhy;

/* A time whose content can be restored, just before something happened. */
typedef struct KybPoint {
  int64_t id;
  /* By this device's clock, in milliseconds since 1970. */
  uint64_t at_ms;
  /* A `KybWhy`. */
  int32_t why;
} KybPoint;

/* The restore points of this device, the newest first. It makes them by itself. */
typedef struct KybPoints KybPoints;
KybCode kyb_points(const KybApp *app, KybPoints **points);
void kyb_points_free(KybPoints *points);
size_t kyb_points_count(const KybPoints *points);
KybPoint kyb_points_get(const KybPoints *points, size_t index);

/* The records that were different at a restore point, in the order of collections and IDs. */
typedef struct KybDifferences KybDifferences;
KybCode kyb_differences(const KybApp *app, int64_t point, KybDifferences **differences);
void kyb_differences_free(KybDifferences *differences);
size_t kyb_differences_count(const KybDifferences *differences);
KybText kyb_differences_collection(const KybDifferences *differences, size_t index);
KybText kyb_differences_id(const KybDifferences *differences, size_t index);
/* The record as it was then, or as it was when this was called. A list with one record, or without
 * any if there was no such record. */
KybList *kyb_differences_record(const KybDifferences *differences, size_t index, bool then);

/* Makes records what they were at that restore point: changes them back, brings them back or
 * deletes them. `chosen` says for each difference whether it is wanted. NULL: all of them. Like any
 * edit this reaches the other devices. It makes another restore point first, to take it back.
 * `count` gets how many records were different, and can be NULL. */
KybCode kyb_restore(const KybApp *app, const KybDifferences *differences, const bool *chosen,
                    size_t *count);
/* Forgets all restore points of this device, and with them what was deleted. */
KybCode kyb_forget_points(const KybApp *app);

/* Writes everything to a new encrypted file, and gives its passphrase. Show it once and keep it nowhere.
 * This needs no network. `path` is in UTF-8. A library that was built without exported files gives
 * KYB_INVALID here and below. */
KybCode kyb_export(const KybApp *app, KybText path, KybBuffer **passphrase);

/* What importing a file would do, or did, in numbers of records. */
typedef struct KybImport {
  /* Set this to `sizeof(KybImport)`. */
  size_t size;
  /* Not here yet. */
  size_t added;
  /* Here with other values. */
  size_t different;
  size_t deleted_here;
  size_t same;
  /* When the file was made, by the clock of the device that made it. */
  uint64_t created_ms;
} KybImport;

/* Opens an exported file and says what importing it would do. */
KybCode kyb_preview_import(const KybApp *app, KybText path, KybText passphrase, KybImport *import);
/* Adds the records that are missing here. With `overwrite`, those that differ or were deleted here also
 * get the file's values. All or nothing. It makes a restore point first. `import` can be NULL. */
KybCode kyb_import(const KybApp *app, KybText path, KybText passphrase, bool overwrite,
                   KybImport *import);

/* Connecting ---------------------------------------------------------------------------------- */

/* The steps of connecting this device with others. No call here waits for the network. The app hears
 * about the next step like about any other change. */
typedef struct KybConnecting KybConnecting;

/* An earlier one of the same app ends. NULL only if something passed makes no sense. */
KybConnecting *kyb_connect(const KybApp *app);
/* Also ends it. The other device learns that it need not wait. */
void kyb_connecting_free(KybConnecting *connecting);
/* Shows a code. `as_admin`: a device that uses it will manage devices too, if this one has a vault
 * already. */
void kyb_connecting_start(const KybConnecting *connecting, bool as_admin);
/* Makes a vault at the service that the options name, for the first device. Ask the user before whether
 * there is another one: two vaults do not become one by themselves. Ends with KYB_STEP_DONE, or with
 * KYB_STEP_CODE and KYB_TROUBLE_NEEDS_LINK. */
void kyb_connecting_create(const KybConnecting *connecting);
/* Something the user typed, pasted or scanned: digits, or any link that Kybisis makes. */
void kyb_connecting_enter(const KybConnecting *connecting, KybText text);
/* The user has compared the values. If this device is let in, `merge` tells whether its records are
 * added to the vault. Otherwise the vault's replace them. */
void kyb_connecting_confirm(const KybConnecting *connecting, bool merge);
/* The user does not want this, or the values are different. Shows a new code. */
void kyb_connecting_decline(const KybConnecting *connecting);
/* The user's answer to KYB_STEP_RESTORED. */
void kyb_connecting_accept_restored(const KybConnecting *connecting);

typedef enum KybStepKind {
  KYB_STEP_OPENING = 0,
  /* Show the code, and take one from another device. */
  KYB_STEP_CODE = 1,
  KYB_STEP_CHECKING = 2,
  /* Both users have to see the same `value`, and say so. */
  KYB_STEP_CONFIRM = 3,
  KYB_STEP_WAITING = 4,
  /* The first copy is on its way. The status has the progress. */
  KYB_STEP_COPYING = 5,
  KYB_STEP_DONE = 6,
  /* The sheet leads to a service that was restored from a backup. Is its copy the right one? */
  KYB_STEP_RESTORED = 7,
  KYB_STEP_FAILED = 8
} KybStepKind;

typedef enum KybTrouble {
  KYB_TROUBLE_NONE = 0,
  /* Nothing that leads to a device, a service or a recovery sheet. */
  KYB_TROUBLE_NOT_A_CODE = 1,
  KYB_TROUBLE_EXPIRED = 2,
  KYB_TROUBLE_USED = 3,
  KYB_TROUBLE_WRONG_DIGITS = 4,
  KYB_TROUBLE_DECLINED = 5,
  /* Digits need to be looked up somewhere, and this app has no relay. */
  KYB_TROUBLE_NO_RELAY = 6,
  KYB_TROUBLE_OTHER_APP = 7,
  KYB_TROUBLE_OLD_SHEET = 8,
  KYB_TROUBLE_OFFLINE = 9,
  /* This device was not allowed to connect others. */
  KYB_TROUBLE_NOT_ADMIN = 10,
  /* Neither device is connected yet. One of them needs a setup link first. */
  KYB_TROUBLE_NO_VAULT = 11,
  KYB_TROUBLE_TWO_VAULTS = 12,
  KYB_TROUBLE_SAME_VAULT = 13,
  /* The setup link was used already or is too old. */
  KYB_TROUBLE_SETUP_REFUSED = 14,
  /* The service lets this address make no more vaults for now. */
  KYB_TROUBLE_TOO_MANY = 15,
  KYB_TROUBLE_FAILED = 16,
  /* The service makes a vault only for whoever has its password or a setup link. Either can be entered
   * now. */
  KYB_TROUBLE_NEEDS_LINK = 17,
  /* The right password can be entered now. */
  KYB_TROUBLE_WRONG_PASSWORD = 18
} KybTrouble;

/* What is not about the present step is 0, false or empty. */
typedef struct KybStep {
  KybStepKind kind;
  /* KYB_STEP_CODE: why the last attempt ended. KYB_STEP_FAILED: what went wrong. */
  KybTrouble trouble;
  /* KYB_STEP_FAILED: for programmers. */
  KybText message;

  /* KYB_STEP_CODE. Without a relay there is no link, and the user can only enter something. */
  KybText link;
  /* To be typed on a device that uses the same relay. */
  KybText digits;
  uint32_t seconds_left;
  /* The QR code with its margin: `qr_width` rows of `qr_width` bytes, 1 where it is dark. */
  const uint8_t *qr;
  uint32_t qr_width;
  /* This is another code than before, and nobody asked for that. */
  bool is_renewed;
  /* A vault was just made with a setup link. */
  bool is_created;

  /* KYB_STEP_CONFIRM: this device lets the other one in. Otherwise it is let in. */
  bool gives;
  /* Neither has a vault. This device makes one, and manages the other. */
  bool makes;
  /* The new device will manage devices too. */
  bool as_admin;
  /* KYB_STEP_CONFIRM and KYB_STEP_WAITING. */
  KybText value;
  /* What the other device calls itself. */
  KybText other;

  /* KYB_STEP_CONFIRM and KYB_STEP_DONE: records on this device. */
  uint64_t count;
  /* KYB_STEP_DONE. */
  KybState state;
} KybStep;

/* The step at this moment. */
KybStep *kyb_connecting_step(const KybConnecting *connecting);
void kyb_step_free(KybStep *step);

/* The vault ----------------------------------------------------------------------------------- */

typedef struct KybDevice {
  /* Identifies the device in calls to this library. */
  uint8_t key[32];
  KybText name;
  bool is_admin;
  bool is_this;
} KybDevice;

/* The vault's devices as last seen. Empty while this one is not connected. */
typedef struct KybDevices KybDevices;
KybDevices *kyb_devices(const KybApp *app);
size_t kyb_devices_count(const KybDevices *devices);
KybDevice kyb_devices_get(const KybDevices *devices, size_t index);
void kyb_devices_free(KybDevices *devices);

/* These wait for the network. */

/* Synchronizes now. The app does so by itself too. The result is in the status. */
KybCode kyb_sync(const KybApp *app);
/* Takes a device out of the vault. It keeps what it has, and gets nothing that is written from now
 * on. Only for administrators. */
KybCode kyb_remove_device(const KybApp *app, const uint8_t key[32]);
/* The user says that a service which was restored from a backup has the right copy. */
KybCode kyb_confirm_restored(const KybApp *app);
/* Moves the vault to another service, and all devices with it. `link` is a setup link from its operator,
 * or its address if anyone can create a vault there. Only for administrators. `has_moved` can be null.
 * It gets false if the vault stays where it is.
 *
 * If this fails, the vault is still here or on its way. This device goes on by itself in
 * KYB_STATE_MOVING, otherwise with kyb_resume_move. There is no recovery sheet at the other service.
 * Offer a new one. */
KybCode kyb_move_to(const KybApp *app, KybText link, bool *has_moved);
/* Goes on with a move that was interrupted, also one that another administrator began. */
KybCode kyb_resume_move(const KybApp *app, bool *has_moved);
/* Gives a move up. It may be too late for that, see `has_moved`. */
KybCode kyb_cancel_move(const KybApp *app, bool *has_moved);
/* The content of the present recovery sheet's QR code, to show it whenever the user wants. `link` gets
 * NULL if there is none, or if another device made it and this one cannot know it. */
KybCode kyb_recovery_sheet(const KybApp *app, KybBuffer **link);
/* Makes a recovery sheet, and gives the content of its QR code. An earlier one stops working, so ask the
 * user first if there is one. */
KybCode kyb_new_recovery_sheet(const KybApp *app, KybBuffer **link);
KybCode kyb_remove_recovery_sheet(const KybApp *app);

typedef struct KybUsage {
  size_t size;
  uint64_t limit_bytes;
  uint64_t used_bytes;
  uint64_t remaining_bytes;
  bool is_over;
} KybUsage;

/* Asks the service how full the vault is. */
KybCode kyb_usage(const KybApp *app, KybUsage *usage);

/* Forgets the vault. The content stays here, and the other devices keep theirs. This does not need
 * the network, but may wait for a request that is on its way. */
KybCode kyb_disconnect(const KybApp *app);

#ifdef __cplusplus
}
#endif

#endif
