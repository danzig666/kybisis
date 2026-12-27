/* Two apps in C that connect with digits. Run by crates/server/tests/c.rs with a real server:
 *
 *   app <address of the server> <folder for the local copies>
 */
#ifndef _WIN32
#define _POSIX_C_SOURCE 200809L
#endif

#include <kybisis.h>

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(condition)                                                                           \
  do {                                                                                             \
    if (!(condition)) {                                                                            \
      KybText m = kyb_message();                                                                   \
      fprintf(stderr, "line %d: %s (%.*s)\n", __LINE__, #condition, (int)m.length, m.data);        \
      exit(1);                                                                                     \
    }                                                                                              \
  } while (0)

static KybText text(const char *given) {
  KybText out;
  out.data = given;
  out.length = strlen(given);
  return out;
}

static size_t count(KybApp *app);

static bool is(KybText given, const char *expected) {
  return given.length == strlen(expected) &&
         (given.length == 0 || memcmp(given.data, expected, given.length) == 0);
}

static void changed(void *context) { *(volatile int *)context = 1; }

/* A network stack that is never asked, because the app is never opened. */
static void send_nothing(void *context, KybRequest *request) {
  (void)context;
  kyb_request_fail(request, text("not here"));
  exit(1);
}

static void count_release(void *context) { ++*(int *)context; }

#ifndef _WIN32
#include <pthread.h>
#include <time.h>

/* A network stack that keeps what it gets until someone decides. */
typedef struct Parked {
  pthread_mutex_t lock;
  pthread_cond_t came;
  KybRequest *requests[16];
  size_t count;
  int released;
} Parked;

static void park(void *context, KybRequest *request) {
  Parked *parked = context;
  pthread_mutex_lock(&parked->lock);
  CHECK(parked->count < 16);
  parked->requests[parked->count++] = request;
  pthread_cond_broadcast(&parked->came);
  pthread_mutex_unlock(&parked->lock);
}

static void let_go(void *context) {
  Parked *parked = context;
  pthread_mutex_lock(&parked->lock);
  parked->released++;
  pthread_cond_broadcast(&parked->came);
  pthread_mutex_unlock(&parked->lock);
}

static void *sync_now(void *app) {
  CHECK(kyb_sync(app) == KYB_CLOSED);
  CHECK(kyb_message().length > 0);
  return NULL;
}

static void *wait_long(void *app) {
  uint64_t seen;
  /* Other news may come first. */
  do {
    seen = kyb_version(app);
    kyb_wait(app, seen, 60000);
  } while (kyb_sync(app) != KYB_CLOSED);
  return NULL;
}

/* Closes a connected app while its requests are open and other threads wait in it. */
static void close_in_the_middle(const char *origin, const char *path) {
  static Parked parked = {PTHREAD_MUTEX_INITIALIZER, PTHREAD_COND_INITIALIZER, {0}, 0, 0};
  KybTransport transport;
  KybOptions options;
  KybApp *app;
  KybHeader header;
  KybBytes body;
  KybFields *fields = kyb_fields_new();
  KybBatch *batch = kyb_batch_new();
  pthread_t threads[2];
  struct timespec pause = {0, 100000000};
  size_t n;
  bool is_signed = false;
  memset(&transport, 0, sizeof transport);
  transport.size = sizeof transport;
  transport.context = &parked;
  transport.send = park;
  transport.release = let_go;
  memset(&options, 0, sizeof options);
  options.size = sizeof options;
  options.path = text(path);
  options.app = text("org.example.c");
  options.transport = &transport;
  CHECK(kyb_open(&options, &app) == KYB_OK);
  pthread_mutex_lock(&parked.lock);
  while (parked.count == 0) pthread_cond_wait(&parked.came, &parked.lock);
  pthread_mutex_unlock(&parked.lock);
  CHECK(kyb_request_method(parked.requests[0]).length >= 3);
  CHECK(kyb_request_url(parked.requests[0]).length > strlen(origin));
  CHECK(memcmp(kyb_request_url(parked.requests[0]).data, origin, strlen(origin)) == 0);
  for (n = 0; n < kyb_request_header_count(parked.requests[0]); n++) {
    header = kyb_request_header(parked.requests[0], n);
    CHECK(header.name.length > 0 && header.value.length > 0);
    is_signed = is_signed || header.value.length > 80;
  }
  CHECK(is_signed);

  CHECK(pthread_create(&threads[0], NULL, sync_now, app) == 0);
  CHECK(pthread_create(&threads[1], NULL, wait_long, app) == 0);
  nanosleep(&pause, NULL);
  kyb_close(app);
  CHECK(pthread_join(threads[0], NULL) == 0 && pthread_join(threads[1], NULL) == 0);
  /* It can still be read, but not used for anything else. */
  CHECK(count(app) == 2);
  CHECK(kyb_sync(app) == KYB_CLOSED);
  CHECK(kyb_batch_put(batch, text("films"), text("3"), fields) == KYB_OK);
  CHECK(kyb_commit(app, batch) == KYB_CLOSED);
  kyb_fields_free(fields);
  kyb_batch_free(batch);
  kyb_close(app);
  kyb_app_free(app);

  /* The requests are still the app's, and the network stack stays until they are answered. */
  pthread_mutex_lock(&parked.lock);
  CHECK(parked.released == 0 && parked.count > 0);
  pthread_mutex_unlock(&parked.lock);
  header.name = text("Content-Type");
  header.value = text("text/plain");
  body.data = (const uint8_t *)"late";
  body.length = 4;
  for (n = 0; n < parked.count; n++) kyb_request_answer(parked.requests[n], 200, &header, 1, body);
  pthread_mutex_lock(&parked.lock);
  while (parked.released == 0) pthread_cond_wait(&parked.came, &parked.lock);
  pthread_mutex_unlock(&parked.lock);
  nanosleep(&pause, NULL);
  pthread_mutex_lock(&parked.lock);
  CHECK(parked.released == 1);
  pthread_mutex_unlock(&parked.lock);
}
#endif

static KybApp *open_app(const char *origin, const char *folder, const char *name, int *rang) {
  char path[1024];
  KybOptions options;
  KybApp *app = NULL;
  snprintf(path, sizeof path, "%s/%s", folder, name);
  memset(&options, 0, sizeof options);
  options.size = sizeof options;
  options.path = text(path);
  options.app = text("org.example.c");
  options.device_name = text(name);
  options.relay = text(origin);
  options.is_shared = true;
  options.is_live = true;
  options.changed = changed;
  options.changed_context = rang;
  CHECK(kyb_open(&options, &app) == KYB_OK);
  CHECK(app != NULL);
  return app;
}

static void put(KybApp *app, const char *id, const char *title) {
  const uint8_t bytes[] = {1, 0, 255};
  const uint8_t list[] = {0x82, 0x01, 0x02}; /* [1, 2] */
  KybBytes some, cbor;
  KybFields *fields = kyb_fields_new();
  KybBatch *batch = kyb_batch_new();
  some.data = bytes;
  some.length = sizeof bytes;
  cbor.data = list;
  cbor.length = sizeof list;
  CHECK(kyb_fields_text(fields, text("title"), text("replaced")) == KYB_OK);
  CHECK(kyb_fields_text(fields, text("title"), text(title)) == KYB_OK);
  CHECK(kyb_fields_integer(fields, text("year"), 1985) == KYB_OK);
  CHECK(kyb_fields_number(fields, text("rating"), 8.5) == KYB_OK);
  CHECK(kyb_fields_bool(fields, text("seen"), true) == KYB_OK);
  CHECK(kyb_fields_null(fields, text("nothing")) == KYB_OK);
  CHECK(kyb_fields_bytes(fields, text("bytes"), some) == KYB_OK);
  CHECK(kyb_fields_cbor(fields, text("list"), cbor) == KYB_OK);
  CHECK(kyb_batch_put(batch, text("films"), text(id), fields) == KYB_OK);
  kyb_fields_free(fields); /* The batch has its own copy. */
  CHECK(kyb_commit(app, batch) == KYB_OK);
  CHECK(kyb_commit(app, batch) == KYB_OK); /* There is nothing left in it. */
  kyb_batch_free(batch);
}

static void check_film(KybApp *app, const char *id, const char *title) {
  KybList *list = kyb_list(app, text("films"));
  KybBuffer *cbor;
  KybText t;
  KybBytes b;
  int64_t n;
  double d;
  bool yes = false;
  size_t at = 99;
  CHECK(kyb_list_find(list, text(id), &at));
  CHECK(!kyb_list_find(list, text("no such film"), &at));
  CHECK(is(kyb_list_id(list, at), id));
  CHECK(kyb_list_text(list, at, text("title"), &t) && is(t, title));
  CHECK(kyb_list_integer(list, at, text("year"), &n) && n == 1985);
  CHECK(kyb_list_number(list, at, text("year"), &d) && d == 1985);
  CHECK(kyb_list_number(list, at, text("rating"), &d) && d == 8.5);
  CHECK(!kyb_list_integer(list, at, text("rating"), &n));
  CHECK(kyb_list_bool(list, at, text("seen"), &yes) && yes);
  CHECK(kyb_list_bytes(list, at, text("bytes"), &b) && b.length == 3 && b.data[2] == 255);
  CHECK(!kyb_list_text(list, at, text("unknown"), &t));
  CHECK(kyb_list_kind(list, at, text("nothing")) == KYB_KIND_NULL);
  CHECK(kyb_list_kind(list, at, text("list")) == KYB_KIND_ARRAY);
  CHECK(kyb_list_kind(list, at, text("unknown")) == KYB_KIND_ABSENT);
  CHECK(kyb_list_field_count(list, at) == 7);
  CHECK(is(kyb_list_field_name(list, at, 0), "bytes"));
  CHECK(kyb_list_field_name(list, at, 7).data == NULL);
  cbor = kyb_list_cbor(list, at);
  CHECK(kyb_buffer_bytes(cbor).length > 7 && kyb_buffer_bytes(cbor).data[0] == 0xa7);
  kyb_buffer_free(cbor);
  kyb_list_free(list);
}

static size_t count(KybApp *app) {
  KybList *list = kyb_list(app, text("films"));
  size_t n = kyb_list_count(list);
  kyb_list_free(list);
  return n;
}

/* Waits for a step, and gives it. */
static KybStep *until(KybApp *app, KybConnecting *connecting, KybStepKind kind) {
  uint64_t seen = 0;
  int tries;
  for (tries = 0; tries < 400; tries++) {
    KybStep *step = kyb_connecting_step(connecting);
    if (step->kind == kind) return step;
    if (step->kind == KYB_STEP_FAILED) {
      fprintf(stderr, "trouble %d: %.*s\n", (int)step->trouble, (int)step->message.length,
              step->message.data);
      exit(1);
    }
    kyb_step_free(step);
    seen = kyb_wait(app, seen, 50);
  }
  fprintf(stderr, "step %d did not come\n", (int)kind);
  exit(1);
}

static void until_count(KybApp *app, size_t wanted) {
  uint64_t seen = 0;
  int tries;
  for (tries = 0; tries < 200 && count(app) != wanted; tries++) seen = kyb_wait(app, seen, 50);
  CHECK(count(app) == wanted);
}

static KybStatus status_of(KybApp *app) {
  KybStatus status;
  memset(&status, 0, sizeof status);
  status.size = sizeof status;
  CHECK(kyb_status(app, &status) == KYB_OK);
  return status;
}

/* Both have the same two films. One exports them, deletes one and imports it again. */
static void files(KybApp *one, KybApp *two, const char *directory) {
  char path[1024];
  char typed[200];
  KybBuffer *buffer;
  KybBytes passphrase;
  KybImport import;
  KybBatch *batch = kyb_batch_new();
  memset(&import, 0, sizeof import);
  snprintf(path, sizeof path, "%s/copy.age", directory);
  CHECK(kyb_export(one, text(path), NULL) == KYB_INVALID);
  CHECK(kyb_export(one, text(path), &buffer) == KYB_OK);
  passphrase = kyb_buffer_bytes(buffer);
  CHECK(passphrase.length > 20 && passphrase.length < sizeof typed);
  memcpy(typed, passphrase.data, passphrase.length);
  typed[passphrase.length] = 0;
  kyb_buffer_free(buffer);
  CHECK(kyb_export(one, text(path), &buffer) == KYB_LOCAL);

  CHECK(kyb_preview_import(one, text(path), text(typed), &import) == KYB_INVALID);
  import.size = sizeof import;
  CHECK(kyb_preview_import(one, text(path), text("wrong"), &import) == KYB_INVALID);
  kyb_batch_delete(batch, text("films"), text("2"));
  CHECK(kyb_commit(one, batch) == KYB_OK && count(one) == 1);
  kyb_batch_free(batch);
  CHECK(kyb_preview_import(one, text(path), text(typed), &import) == KYB_OK);
  CHECK(import.deleted_here == 1 && import.same == 1 && import.added == 0 && import.created_ms > 0);
  CHECK(count(one) == 1);
  CHECK(kyb_import(one, text(path), text(typed), false, NULL) == KYB_OK && count(one) == 1);
  CHECK(kyb_import(one, text(path), text(typed), true, &import) == KYB_OK && count(one) == 2);
  CHECK(kyb_import(one, text(path), text(typed), true, &import) == KYB_OK && import.same == 2);
  until_count(two, 2);
}

/* `one` had one film before it connected, and then got `two`'s. Takes that back, and back again. */
static void restore(KybApp *one, KybApp *two) {
  KybPoints *points;
  KybPoint point;
  KybDifferences *all;
  KybList *record;
  KybText title;
  bool none = false;
  size_t n;
  CHECK(kyb_points(one, &points) == KYB_OK && kyb_points_count(points) >= 1);
  point = kyb_points_get(points, kyb_points_count(points) - 1);
  CHECK(point.id > 0 && point.why == KYB_WHY_CONNECT && point.at_ms > 1600000000000);
  CHECK(kyb_points_get(points, 99).id == 0);
  kyb_points_free(points);
  CHECK(kyb_differences(one, point.id + 99, &all) == KYB_INVALID);
  CHECK(kyb_differences(one, point.id, &all) == KYB_OK && kyb_differences_count(all) == 1);
  CHECK(is(kyb_differences_collection(all, 0), "films") && is(kyb_differences_id(all, 0), "2"));
  record = kyb_differences_record(all, 0, true);
  CHECK(record != NULL && kyb_list_count(record) == 0);
  kyb_list_free(record);
  record = kyb_differences_record(all, 0, false);
  CHECK(kyb_list_count(record) == 1 && is(kyb_list_id(record, 0), "2"));
  CHECK(kyb_list_text(record, 0, text("title"), &title) && is(title, "\xc3\x81lom"));
  kyb_list_free(record);
  CHECK(kyb_differences_record(all, 1, true) == NULL);
  CHECK(kyb_restore(one, all, &none, &n) == KYB_OK && n == 0 && count(one) == 2);
  CHECK(kyb_restore(one, all, NULL, &n) == KYB_OK && n == 1 && count(one) == 1);
  kyb_differences_free(all);
  until_count(two, 1);

  CHECK(kyb_points(one, &points) == KYB_OK);
  point = kyb_points_get(points, 0);
  CHECK(point.why == KYB_WHY_RESTORE);
  kyb_points_free(points);
  CHECK(kyb_differences(one, point.id, &all) == KYB_OK);
  CHECK(kyb_restore(one, all, NULL, NULL) == KYB_OK && count(one) == 2);
  kyb_differences_free(all);
  until_count(two, 2);
  CHECK(kyb_forget_points(one) == KYB_OK && kyb_points(one, &points) == KYB_OK);
  CHECK(kyb_points_count(points) == 0);
  kyb_points_free(points);
}

/* `one` deletes a film and takes that back, and `two` hears of both. */
static void undo(KybApp *one, KybApp *two) {
  KybRecent *recent;
  KybChange change;
  KybList *record;
  KybText title;
  KybBatch *batch = kyb_batch_new();
  kyb_batch_delete(batch, text("films"), text("2"));
  CHECK(kyb_commit(one, batch) == KYB_OK && count(one) == 1);
  kyb_batch_free(batch);
  until_count(two, 1);
  CHECK(kyb_recent(one, 1, &recent) == KYB_OK && kyb_recent_count(recent) == 1);
  change = kyb_recent_get(recent, 0);
  CHECK(change.id > 0 && change.at_ms > 1600000000000 && !change.is_replaced && change.records == 1);
  CHECK(is(kyb_recent_collection(recent, 0, 0), "films") && is(kyb_recent_id(recent, 0, 0), "2"));
  record = kyb_recent_record(recent, 0, 0, true);
  CHECK(kyb_list_text(record, 0, text("title"), &title) && is(title, "\xc3\x81lom"));
  kyb_list_free(record);
  record = kyb_recent_record(recent, 0, 0, false);
  CHECK(record != NULL && kyb_list_count(record) == 0);
  kyb_list_free(record);
  CHECK(kyb_recent_record(recent, 0, 1, true) == NULL && kyb_recent_get(recent, 1).id == 0);
  CHECK(kyb_recent_id(recent, 0, 1).length == 0);
  kyb_recent_free(recent);
  CHECK(kyb_undo(one, change.id + 99) == KYB_INVALID);
  CHECK(kyb_undo(one, change.id) == KYB_OK && count(one) == 2);
  until_count(two, 2);
  CHECK(kyb_undo(one, 0) == KYB_OK && count(one) == 1);
  CHECK(kyb_undo(one, 0) == KYB_OK && count(one) == 2);
  until_count(two, 2);
}

/* None of this may do any harm. */
static void misuse(KybApp *app, const char *folder) {
  const char *broken = "\xff\xfe";
  KybText bad;
  KybOptions options;
  KybStatus status;
  KybFields *fields = kyb_fields_new();
  KybBatch *batch = kyb_batch_new();
  KybApp *none = NULL;
  KybTransport transport;
  int released = 0;
  size_t index;
  bad.data = broken;
  bad.length = 2;
  CHECK(kyb_open(NULL, &none) == KYB_INVALID && none == NULL);
  memset(&options, 0, sizeof options);
  CHECK(kyb_open(&options, &none) == KYB_INVALID && none == NULL);
  options.size = sizeof options;
  CHECK(kyb_open(&options, &none) == KYB_INVALID && none == NULL);
  CHECK(kyb_message().length > 0);
  /* What the app gave for its network stack stays the app's if opening fails, early or late. */
  memset(&transport, 0, sizeof transport);
  transport.context = &released;
  transport.send = send_nothing;
  transport.release = count_release;
  options.transport = &transport;
  options.app = text("org.example.c");
  options.path = text(folder); /* Not a file. */
  CHECK(kyb_open(&options, &none) == KYB_INVALID && none == NULL);
  transport.size = sizeof transport;
  CHECK(kyb_open(&options, &none) != KYB_OK && none == NULL);
  CHECK(released == 0);
  CHECK(kyb_status(NULL, &status) == KYB_INVALID);
  status.size = 3;
  CHECK(kyb_status(app, &status) == KYB_INVALID);
  CHECK(kyb_fields_text(fields, text("title"), bad) == KYB_INVALID);
  bad.data = NULL;
  CHECK(kyb_fields_text(fields, bad, text("title")) == KYB_INVALID);
  CHECK(kyb_fields_integer(fields, text("n"), INT64_MAX) == KYB_INVALID);
  CHECK(kyb_fields_integer(fields, text("n"), INT64_MIN) == KYB_INVALID);
  CHECK(kyb_batch_put(batch, text("films"), text("x"), NULL) == KYB_INVALID);
  CHECK(kyb_batch_delete(batch, text("films"), text("no such film")) == KYB_OK);
  CHECK(kyb_commit(app, batch) == KYB_EDIT);
  CHECK(kyb_message().length > 0);
  CHECK(kyb_list(NULL, text("films")) == NULL);
  CHECK(kyb_list_count(NULL) == 0);
  CHECK(kyb_list_id(NULL, 0).length == 0);
  CHECK(!kyb_list_find(NULL, text("x"), &index));
  CHECK(kyb_connect(NULL) == NULL);
  CHECK(kyb_sync(NULL) == KYB_INVALID);
  CHECK(kyb_points(app, NULL) == KYB_INVALID);
  CHECK(kyb_restore(app, NULL, NULL, NULL) == KYB_INVALID);
  CHECK(kyb_recent(app, 1, NULL) == KYB_INVALID && kyb_recent_count(NULL) == 0);
  CHECK(kyb_undo(NULL, 0) == KYB_INVALID);
  CHECK(kyb_differences_count(NULL) == 0 && kyb_points_count(NULL) == 0);
  CHECK(kyb_new_recovery_sheet(app, NULL) == KYB_INVALID);
  kyb_fields_free(fields);
  kyb_batch_free(batch);
  kyb_fields_free(NULL);
  kyb_batch_free(NULL);
  kyb_list_free(NULL);
  kyb_recent_free(NULL);
  kyb_points_free(NULL);
  kyb_differences_free(NULL);
  kyb_buffer_free(NULL);
  kyb_step_free(NULL);
  kyb_devices_free(NULL);
  kyb_connecting_free(NULL);
  kyb_close(NULL);
  kyb_app_free(NULL);
}

int main(int argc, char **argv) {
  int rang[2] = {0, 0};
  KybApp *one, *two;
  KybConnecting *shows, *types;
  KybStep *step, *other;
  KybDevices *devices;
  KybStatus status;
  KybUsage usage;
  KybBuffer *sheet;
  size_t dark = 0, n;
  CHECK(argc == 3);
  CHECK(kyb_abi() == KYB_ABI);

  one = open_app(argv[1], argv[2], "TV one", &rang[0]);
  two = open_app(argv[1], argv[2], "TV two", &rang[1]);
  put(one, "1", "Ran");
  put(two, "2", "\xc3\x81lom"); /* Not only ASCII. */
  CHECK(rang[0] && rang[1]);
  check_film(one, "1", "Ran");
  check_film(two, "2", "\xc3\x81lom");
  misuse(one, argv[2]);
  status = status_of(one);
  CHECK(status.state == KYB_STATE_LOCAL && !status.is_connected && status.pending == 1);

  shows = kyb_connect(one);
  types = kyb_connect(two);
  kyb_connecting_start(shows, false);
  step = until(one, shows, KYB_STEP_CODE);
  CHECK(step->trouble == KYB_TROUBLE_NONE && step->seconds_left > 60);
  CHECK(step->digits.length > 8 && step->link.length > 20);
  for (n = 0; n < (size_t)step->qr_width * step->qr_width; n++) dark += step->qr[n];
  CHECK(step->qr_width > 20 && dark > n / 5 && dark < n / 2 + n / 5);
  kyb_connecting_enter(types, step->digits);
  kyb_step_free(step);
  step = until(one, shows, KYB_STEP_CONFIRM);
  other = until(two, types, KYB_STEP_CONFIRM);
  CHECK(step->value.length > 0 && step->value.length == other->value.length);
  CHECK(memcmp(step->value.data, other->value.data, step->value.length) == 0);
  CHECK(is(step->other, "TV two") && is(other->other, "TV one"));
  CHECK(!step->gives && other->gives && other->makes && step->count == 1);
  kyb_step_free(step);
  kyb_step_free(other);
  kyb_connecting_confirm(shows, true);
  kyb_connecting_confirm(types, true);
  kyb_step_free(until(one, shows, KYB_STEP_DONE));
  kyb_step_free(until(two, types, KYB_STEP_DONE));
  until_count(one, 2);
  until_count(two, 2);
  check_film(one, "2", "\xc3\x81lom");
  kyb_connecting_free(shows);
  restore(one, two);
  undo(one, two);
  files(one, two, argv[2]);

  CHECK(kyb_sync(two) == KYB_OK);
  status = status_of(two);
  CHECK(status.state == KYB_STATE_CURRENT && status.is_connected && status.is_admin);
  CHECK(status.pending == 0 && status.synced_ms > 0 && !status.has_recovery_sheet);
  memset(&usage, 0, sizeof usage);
  usage.size = sizeof usage;
  CHECK(kyb_usage(two, &usage) == KYB_OK);
  CHECK(usage.used_bytes > 0 && usage.used_bytes + usage.remaining_bytes == usage.limit_bytes);
  CHECK(kyb_new_recovery_sheet(two, &sheet) == KYB_OK);
  CHECK(kyb_buffer_bytes(sheet).length > 40);
  kyb_buffer_free(sheet);
  CHECK(status_of(two).has_recovery_sheet);
  CHECK(kyb_new_recovery_sheet(one, &sheet) == KYB_REFUSED);

  /* As after switching it off and on, with the connecting of the other one still there. */
  kyb_app_free(one);
#ifndef _WIN32
  {
    char path[1024];
    snprintf(path, sizeof path, "%s/TV one", argv[2]);
    close_in_the_middle(argv[1], path);
  }
#endif
  one = open_app(argv[1], argv[2], "TV one", &rang[0]);
  CHECK(count(one) == 2 && status_of(one).is_connected);
  devices = kyb_devices(two);
  CHECK(kyb_devices_count(devices) == 2);
  for (n = 0; n < 2; n++) {
    KybDevice device = kyb_devices_get(devices, n);
    CHECK(is(device.name, device.is_this ? "TV two" : "TV one"));
    if (!device.is_this) CHECK(kyb_remove_device(two, device.key) == KYB_OK);
  }
  kyb_devices_free(devices);
  for (n = 0; n < 200 && status_of(one).state != KYB_STATE_REMOVED; n++)
    kyb_wait(one, kyb_version(one), 50);
  CHECK(status_of(one).state == KYB_STATE_REMOVED);
  CHECK(kyb_disconnect(one) == KYB_OK && kyb_disconnect(two) == KYB_OK);
  CHECK(status_of(one).state == KYB_STATE_LOCAL && count(one) == 2);

  /* Anyone can make a vault here, so a first device needs only the address. */
  shows = kyb_connect(one);
  kyb_connecting_create(shows);
  step = until(one, shows, KYB_STEP_DONE);
  CHECK(step->trouble == KYB_TROUBLE_NONE && step->count == 2);
  kyb_step_free(step);
  kyb_connecting_free(shows);
  CHECK(status_of(one).is_connected && status_of(one).is_admin);

  /* Nothing rings after closing, and what is left over can still be used and freed. */
  kyb_app_free(one);
  kyb_app_free(two);
  rang[1] = 0;
  kyb_connecting_start(types, false);
  kyb_step_free(kyb_connecting_step(types));
  kyb_connecting_free(types);
  CHECK(!rang[1]);
  puts("fine");
  return 0;
}
