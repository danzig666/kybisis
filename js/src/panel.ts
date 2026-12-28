// The settings page for syncing, as one element. It works with a pointer, a keyboard, a screen
// reader and a television's remote control.
//
// Everything is in a closed shadow root, so that the page's style does not change it. For a script on
// somebody else's page this is a separation and no protection.

import { isTelevision } from "./background.ts";
import { Connecting, isAsking, type Step } from "./connecting.ts";
import type { Difference, ImportPreview, Kybisis, Recent, RestorePoint, Status, StorageUsage } from "./kybisis.ts";
import { keyOf } from "./replica.ts";
import { messagesFor, type Messages } from "./messages.ts";
import { SyncError } from "./service.ts";

export interface PanelOptions {
  /** A language tag. Default: the page's or the browser's. */
  language?: string;
  /** Whether the user has a remote control. Default: on televisions. */
  remote?: boolean;
  /** What "Recently changed" calls a record. Default: its title or name, or its ID. */
  describe?: (collection: string, id: string, fields: { [name: string]: unknown } | undefined) => string;
}

export interface Panel {
  element: HTMLElement;
  /**
   * Puts the focus on what the user most likely wants. Nothing outside can reach the buttons inside,
   * so an app for a remote control calls this, or `element.focus()`, when the user goes to the panel.
   * At the edge of the panel, arrow keys are left to the app.
   */
  focus(): void;
  /** Ends a connection that is not complete. Call this when the page with the element closes. */
  close(): void;
}

const STYLE = `
:host { display: block; }
.panel { --ink: var(--kybisis-ink, #22201c); --dim: var(--kybisis-dim, #625d53); --line: var(--kybisis-line, #cfc9bd);
  --back: var(--kybisis-background, #fff); --accent: var(--kybisis-accent, #0b6b57); --on: var(--kybisis-on-accent, #fff);
  --bad: var(--kybisis-error, #a93a24);
  color: var(--ink); background: var(--back); font: 16px/1.45 system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
  max-width: 44em; box-sizing: border-box; padding: 1.25em; text-align: start; }
@media (prefers-color-scheme: dark) { .panel:not(.light) { --ink: var(--kybisis-ink, #f1efe9); --dim: var(--kybisis-dim, #aaa69b);
  --line: var(--kybisis-line, #46484e); --back: var(--kybisis-background, #191b1f); --accent: var(--kybisis-accent, #7fd6bf);
  --on: var(--kybisis-on-accent, #10231e); --bad: var(--kybisis-error, #ff9d86); } }
.panel.remote { font-size: 24px; max-width: none; }
.panel *, .panel *::before { box-sizing: border-box; }
h2, h3, p, ul { margin: 0 0 .75em; padding: 0; }
h2 { font-size: 1.3em; line-height: 1.25; font-weight: 600; }
h2:focus { outline: none; }
h3 { font-size: 1em; font-weight: 600; margin-top: 1.5em; }
.dim { color: var(--dim); }
.bad { color: var(--bad); }
button, input { font: inherit; color: inherit; }
button { background: transparent; border: 1px solid var(--line); border-radius: .4em; padding: .5em 1em; margin: 0 .5em .5em 0;
  text-align: start; cursor: pointer; min-height: 2.75em; }
button.main { background: var(--accent); border-color: var(--accent); color: var(--on); font-weight: 600; }
button[disabled] { opacity: .5; cursor: default; }
:focus { outline: 3px solid var(--accent); outline-offset: 2px; }
.panel:not(.remote) :focus:not(:focus-visible) { outline: none; }
.code { display: grid; grid-template-columns: minmax(0, 1fr); gap: 1.25em; }
@media (min-width: 36em) { .code.two { grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); } }
.qr { display: block; width: 100%; max-width: 13em; height: auto; background: #fff; }
.value { font: 600 1.7em/1.25 ui-monospace, Menlo, Consolas, monospace; letter-spacing: .04em; overflow-wrap: anywhere; word-break: break-word; }
.entry { display: block; width: 100%; min-height: 2.6em; margin: .4em 0 .6em; padding: .4em .6em; background: transparent;
  border: 1px solid var(--line); border-radius: .4em; font-size: 1.1em; }
.pad { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: .3em; margin-bottom: .6em; }
.pad button { margin: 0; min-height: 0; padding: .25em 0; text-align: center; }
label { display: block; }
.check { display: flex; align-items: center; margin-bottom: 1em; }
.check input { width: 1.2em; height: 1.2em; margin: 0 .6em 0 0; flex: none; }
ul { list-style: none; border-top: 1px solid var(--line); }
li { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; padding: .5em 0; border-bottom: 1px solid var(--line); }
li > span { flex: 1 1 12em; min-width: 0; overflow-wrap: anywhere; margin-right: 1em; }
li button { margin: .15em 0; }
progress { width: 100%; accent-color: var(--accent); }
video, canvas.camera { width: 100%; max-width: 24em; display: block; margin-bottom: .75em; background: #000; }
.hidden { position: absolute; width: 1px; height: 1px; overflow: hidden; clip: rect(0 0 0 0); white-space: nowrap; }
@media print { button { display: none; } }
`;

type View = "home" | "another" | "connect" | "scan" | "recent" | "points" | "point" | "recovery" | "file" | "sure";
type Child = Node | string | false | undefined | null;

export function panel(sync: Kybisis, options: PanelOptions = {}): Panel {
  const drawn = new Drawn(sync, options);
  return { element: drawn.element, focus: () => drawn.focus(), close: () => drawn.close() };
}

/** Asks before something that cannot be taken back. */
interface Question {
  text: string;
  yes: string;
  run: () => Promise<unknown>;
  back: View;
  busy?: string;
}

/** So many rows appear at a time. */
const MANY = 50;

class Drawn {
  readonly element: HTMLElement;
  private readonly sync: Kybisis;
  private readonly texts: Messages;
  private readonly language: string;
  private readonly remote: boolean;
  private readonly describe: NonNullable<PanelOptions["describe"]>;
  private readonly body: HTMLElement;
  private readonly live: HTMLElement;
  private readonly flow: Connecting;
  private readonly endStatus: () => void;

  private view: View = "home";
  private step: Step = { is: "opening" };
  private status: Status;
  private usage: StorageUsage | undefined;
  private typed = "";
  private asAdmin = false;
  /** This device makes a vault, and does not look for another one. */
  private isFirst = false;
  private question: Question | undefined;
  private busy: string | undefined;
  private problem: string | undefined;
  /** The access code before this one may still work. */
  private lingers = false;
  private exported: { file: Uint8Array; passphrase: string } | undefined;
  private preview: ImportPreview | undefined;
  private point: RestorePoint | undefined;
  /** What the user does not want back from it. */
  private readonly left = new Set<string>();
  private shown = MANY;
  /** Kept while the rest is drawn again, or the user would have to choose the file again. */
  private readonly chosen: HTMLInputElement;
  private readonly passphrase: HTMLInputElement;
  private notice: string | undefined;
  private endCamera: () => void = () => {};
  private closed = false;

  constructor(sync: Kybisis, options: PanelOptions) {
    this.sync = sync;
    this.language = options.language || document.documentElement.lang || navigator.language || "en";
    this.texts = messagesFor(this.language);
    this.remote = options.remote ?? isTelevision();
    this.describe = options.describe ?? ((_collection, id, fields) => {
      const name = fields?.title ?? fields?.name;
      return typeof name === "string" && name ? name : id;
    });
    this.element = document.createElement("div");
    const root = this.element.attachShadow({ mode: "closed" });
    addStyle(root);
    this.body = this.el("section", { className: `panel${this.remote ? " remote" : ""}` });
    this.body.setAttribute("aria-label", this.texts.title);
    this.body.lang = messagesFor(this.language) === messagesFor("hu") ? "hu" : "en";
    this.live = this.el("div", { className: "hidden" });
    this.chosen = this.el("input", { type: "file", className: "entry" });
    this.chosen.dataset.name = "chosen";
    this.passphrase = this.el("input", { type: "text", className: "entry", autocomplete: "off" });
    this.passphrase.dataset.name = "passphrase";
    this.live.setAttribute("role", "status");
    root.appendChild(this.body);
    root.appendChild(this.live);
    this.body.addEventListener("keydown", (event) => this.key(event));
    if (this.remote) {
      this.element.tabIndex = -1;
      this.element.style.outline = "none";
      // This also hears when something inside gets the focus. Then there is nothing to do.
      this.element.addEventListener("focus", () => this.focus());
    }

    this.status = sync.status;
    this.flow = new Connecting(sync, (step) => this.onStep(step));
    this.endStatus = sync.onStatus((status) => {
      const before = this.status.state;
      this.status = status;
      if (this.view === "home") {
        this.draw();
        if (before !== status.state) this.say(this.texts.state[status.state]);
      } else if (this.view === "connect" && this.step.is === "copying") {
        this.draw();
      }
    });
    this.draw();
    void this.ask();
  }

  focus(): void {
    if (this.focused()) return;
    const all = Array.from(this.body.querySelectorAll<HTMLElement>("[data-name]"));
    const first = all.filter((e) => e.classList.contains("main"))[0] ?? all[0];
    const title = this.body.querySelector("h2")!;
    // A remote control needs something to press. A screen reader starts with the title.
    (this.remote ? (first ?? title) : title).focus();
  }

  close(): void {
    this.closed = true;
    this.endCamera();
    this.flow.close();
    this.endStatus();
  }

  // Moving around ------------------------------------------------------------------------------

  private go(view: View): void {
    if (this.view === "connect" && view !== "connect" && view !== "sure" && view !== "scan") this.flow.close();
    if (this.view === "scan") this.endCamera();
    this.view = view;
    if (view !== "home") this.notice = undefined;
    this.problem = undefined;
    if (view !== "recovery") this.lingers = false;
    this.exported = undefined;
    this.preview = undefined;
    this.chosen.value = "";
    this.passphrase.value = "";
    this.draw(true);
    if (view === "home") void this.ask();
  }

  /** The first of all devices has nothing to connect to. Only the user knows which one that is. */
  private begin(): void {
    if (this.flow.lets) this.connect();
    else this.go("another");
  }

  /** `isFirst`: makes a vault. */
  private connect(isFirst = false): void {
    this.typed = "";
    this.isFirst = isFirst;
    this.step = { is: isFirst ? "checking" : "opening" };
    this.go("connect");
    if (isFirst) void this.flow.create();
    else this.flow.start(this.asAdmin);
  }

  private another(title: HTMLElement): Child[] {
    const { texts: t } = this;
    title.textContent = t.begin;
    return [
      this.p(t.another),
      this.el("div", {},
        this.button("existing", t.anotherYes, () => this.connect(), "main"),
        this.button("first", t.anotherNo, () => this.connect(true)),
        this.back(),
      ),
    ];
  }

  /** Gives up the vault of this device, to go to that of another one with everything. */
  private combine(): void {
    const { texts: t, sync } = this;
    const devices = sync.devices();
    const isLast = devices.length > 1 && !devices.some((d) => d.isAdmin && !d.isThis);
    this.sure({
      text: isLast ? `${t.combineSure} ${t.combineLast}` : t.combineSure,
      yes: t.combine,
      run: async () => {
        await sync.disconnect();
        this.connect();
      },
    });
  }

  private onStep(step: Step): void {
    const before = this.step;
    this.step = step;
    if (step.is === "code" && !isAsking(step)) this.isFirst = false;
    // Another code on the same screen must not take the focus or what was typed.
    const isSame = before.is === step.is;
    if (step.is === "code" && step.trouble === undefined && !isSame) this.typed = "";
    if (this.view === "connect") this.draw(!isSame);
    const t = this.texts;
    if (step.is === "code") this.say(step.trouble ? t.trouble[step.trouble] : step.isRenewed ? t.renewed : "");
    if (step.is === "confirm") this.say(`${this.confirmTitle(step)} ${t.same} ${step.value}`);
    if (step.is === "done") this.say(this.isFirst ? t.created : t.done(step.count));
    if (step.is === "failed") this.say(t.trouble[step.trouble]);
  }

  private say(text: string): void {
    if (text) this.live.textContent = text;
  }

  private async ask(): Promise<void> {
    if (!this.sync.status.isConnected) return;
    try {
      this.usage = await this.sync.storageUsage();
      if (this.view === "home" && !this.closed) this.draw();
    } catch {
      // The status says what is wrong.
    }
  }

  /** Runs something that takes a while, and shows what went wrong with it. */
  private async during(text: string, run: () => Promise<unknown>): Promise<boolean> {
    this.busy = text;
    this.problem = undefined;
    this.draw();
    this.say(text);
    try {
      await run();
      return true;
    } catch (error) {
      const offline = error instanceof SyncError && error.problem === "offline";
      this.problem = offline ? this.texts.trouble.offline : `${this.texts.trouble.failed} ${(error as Error).message}`;
      this.say(this.problem);
      return false;
    } finally {
      this.busy = undefined;
      if (!this.closed) this.draw();
    }
  }

  private sure(question: Omit<Question, "back">): void {
    this.question = { ...question, back: this.view };
    this.view = "sure";
    this.problem = undefined;
    this.draw(true);
  }

  /** Arrow keys move the focus to what lies in that direction. */
  private key(event: KeyboardEvent): void {
    // 461 and 10009 are the back keys of webOS and Tizen.
    const back = event.key === "Escape" || event.keyCode === 461 || event.keyCode === 10009;
    if (back && this.view !== "home") {
      event.preventDefault();
      event.stopPropagation();
      if (this.view === "sure") return this.go(this.question!.back);
      return this.go(this.view === "scan" ? "connect" : this.view === "point" ? "points" : "home");
    }
    if (!this.remote) return;
    const digit = /^[0-9]$/.exec(event.key)?.[0] ?? digitOf(event.keyCode);
    if (digit !== undefined && this.view === "connect" && this.step.is === "code" && !isAsking(this.step)) {
      event.preventDefault();
      return this.type(digit);
    }
    const on = this.focused();
    if (event.key === "Enter" && on instanceof HTMLInputElement && on.type === "checkbox") {
      // Browsers only do this for the space bar, which a remote control does not have.
      event.preventDefault();
      return on.click();
    }
    const direction = { 37: [-1, 0], 38: [0, -1], 39: [1, 0], 40: [0, 1] }[event.keyCode];
    if (!direction) return;
    const from = this.focused();
    const all = Array.from(this.body.querySelectorAll<HTMLElement>("button:not([disabled]), input"));
    const target = from ? nearest(from, all, direction[0]!, direction[1]!) : all[0];
    // At the edge, the page around this may have something.
    if (!target) return;
    event.preventDefault();
    event.stopPropagation();
    target.focus();
  }

  private focused(): HTMLElement | undefined {
    const active = (this.body.getRootNode() as ShadowRoot).activeElement;
    return active && this.body.contains(active) ? (active as HTMLElement) : undefined;
  }

  private type(digit: string | null): void {
    this.typed = digit === null ? this.typed.slice(0, -1) : (this.typed.replace(/\D/g, "") + digit).slice(0, 10);
    this.draw();
  }

  // Drawing ------------------------------------------------------------------------------------

  private el<K extends keyof HTMLElementTagNameMap>(
    tag: K,
    properties: Partial<HTMLElementTagNameMap[K]> = {},
    ...children: Child[]
  ): HTMLElementTagNameMap[K] {
    const node = Object.assign(document.createElement(tag), properties);
    for (const child of children) {
      if (child) node.appendChild(typeof child === "string" ? document.createTextNode(child) : child);
    }
    return node;
  }

  private p(text: string | undefined | false, className = ""): HTMLElement | undefined {
    return text ? this.el("p", { className, textContent: text }) : undefined;
  }

  private button(name: string, text: string, run: () => unknown, className = ""): HTMLButtonElement {
    const button = this.el("button", { type: "button", textContent: text, className });
    button.dataset.name = name;
    button.disabled = this.busy !== undefined;
    button.addEventListener("click", () => void run());
    return button;
  }

  private back(to: View = "home"): HTMLButtonElement {
    return this.button("back", this.texts.back, () => this.go(to));
  }

  /** `isNew`: another screen, so the focus goes to its beginning. */
  private draw(isNew = false): void {
    const focused = this.focused();
    const name = focused?.dataset.name;
    const selection = focused instanceof HTMLInputElement && focused.type === "text" ? focused.selectionStart : null;
    const hadFocus = focused !== undefined;
    const title = this.el("h2", { tabIndex: -1 });
    const views: Record<View, () => Child[]> = {
      home: () => this.home(title),
      another: () => this.another(title),
      connect: () => this.connecting(title),
      scan: () => this.scan(title),
      recent: () => this.recent(title),
      points: () => this.points(title),
      point: () => this.difference(title),
      recovery: () => this.recovery(title),
      file: () => this.file(title),
      sure: () => this.surely(title),
    };
    const children = views[this.view]();
    this.body.textContent = "";
    this.body.appendChild(title);
    for (const child of [this.p(this.problem, "bad"), this.p(this.busy, "dim"), ...children]) {
      if (child) this.body.appendChild(typeof child === "string" ? document.createTextNode(child) : child);
    }
    const all = Array.from(this.body.querySelectorAll<HTMLElement>("[data-name]"));
    const again = name === undefined || isNew ? undefined : all.filter((e) => e.dataset.name === name)[0];
    if (again && hadFocus) {
      again.focus();
      if (selection !== null && again instanceof HTMLInputElement) again.setSelectionRange(selection, selection);
    } else if (isNew || hadFocus) {
      this.focus();
    }
  }

  private home(title: HTMLElement): Child[] {
    const { texts: t, status, sync, usage } = this;
    title.textContent = t.title;
    const { progress, syncedMs, state, isConnected } = status;
    const isOut = !isConnected || state === "removed";
    const canAdd = isOut || status.isAdmin;
    const devices = sync.devices();
    const bad = state === "full" || state === "storage" || state === "failing" || state === "clock" || state === "restored";
    return [
      this.p(t.state[state], bad ? "bad" : ""),
      status.movedTo !== undefined && (state === "unavailable" || state === "failing")
        ? this.p(t.movedTo(status.movedTo.replace(/^https?:\/\//, "")), "bad")
        : undefined,
      state === "failing" && status.error ? this.p(status.error.message, "dim") : undefined,
      progress && this.progress(progress.done, progress.of),
      !isOut && status.pending > 0 ? this.p(t.pending(status.pending), "dim") : undefined,
      !isOut && state !== "current" && syncedMs !== undefined
        ? this.p(t.synced(new Date(syncedMs).toLocaleString(this.language)), "dim")
        : undefined,
      this.notice ? this.p(this.notice) : undefined,
      this.el("div", {},
        canAdd && this.button("connect", isOut ? t.begin : t.connect, () => this.begin(), "main"),
        ["unavailable", "offline", "full", "failing", "clock", "storage"].indexOf(state) >= 0 &&
          this.button("retry", t.retry, () => sync.sync()),
        state === "restored" && status.isAdmin &&
          this.button("restored", t.confirmBackup, () =>
            this.sure({ text: t.restored, yes: t.restoredYes, run: () => sync.confirmRestored() })),
      ),
      devices.length > 0 && this.el("h3", { textContent: t.devices }),
      devices.length > 0 &&
        this.el("ul", {}, ...devices.map((device) => {
          const about = [device.isThis && t.thisDevice, device.isAdmin && t.manages].filter(Boolean).join(", ");
          const name = device.name || t.unnamed;
          const remove = this.button(`remove ${device.key}`, t.remove, () =>
            this.sure({
              text: device.isAdmin && sync.hasRecoverySheet ? `${t.removeSure(name)} ${t.removeCode}` : t.removeSure(name),
              yes: t.remove,
              busy: t.removing,
              run: () => sync.removeDevice(device.key),
            }));
          remove.setAttribute("aria-label", `${t.remove}: ${name}`);
          return this.el("li", {},
            this.el("span", {}, name, about ? this.el("span", { className: "dim", textContent: ` (${about})` }) : undefined),
            status.isAdmin && !device.isThis && remove,
          );
        })),
      usage?.connected && !isOut ? this.p(t.usage(this.size(usage.usedBytes), this.size(usage.limitBytes)), "dim") : undefined,
      !isOut && status.isAdmin && !sync.hasRecoverySheet ? this.p(t.recoveryNone) : undefined,
      this.el("div", {},
        !isOut && status.isAdmin && this.button("recovery", t.recovery, () => this.go("recovery")),
        this.button("recent", t.recent, () => this.go("recent")),
        this.button("points", t.earlier, () => this.go("points")),
        !this.remote && this.button("file", t.file, () => this.go("file")),
        isConnected && this.button("disconnect", t.disconnect, () =>
          this.sure({ text: t.disconnectSure, yes: t.disconnect, run: () => sync.disconnect() })),
      ),
    ];
  }

  private size(bytes: number): string {
    const [value, unit] = bytes < 1024 * 1024 ? [bytes / 1024, "KiB"] : [bytes / 1024 / 1024, "MiB"];
    return `${value.toLocaleString(this.language, { maximumFractionDigits: value < 10 ? 1 : 0 })} ${unit}`;
  }

  private progress(done: number, of: number): HTMLElement {
    const text = this.texts.progress(done, of);
    const bar = this.el("progress", { max: of, value: done });
    bar.setAttribute("aria-label", text);
    return this.el("div", {}, bar, this.p(text, "dim"));
  }

  private surely(title: HTMLElement): Child[] {
    const { texts: t, question } = this;
    if (!question) return [];
    title.textContent = question.yes;
    const run = async () => {
      if (await this.during(question.busy ?? t.opening, question.run)) this.go(question.back);
    };
    return [
      this.p(question.text),
      this.el("div", {},
        // The careful answer comes first, so that nobody gives the other one by pressing twice.
        this.button("back", t.cancel, () => this.go(question.back)),
        this.button("yes", question.yes, run),
      ),
    ];
  }

  private confirmTitle(step: Extract<Step, { is: "confirm" }>): string {
    const other = step.other || this.texts.unnamed;
    if (step.makes) return this.texts.confirmMake(other);
    return step.direction === "give" ? this.texts.confirmGive(other) : this.texts.confirmTake(other);
  }

  private connecting(title: HTMLElement): Child[] {
    const { texts: t, step, flow } = this;
    title.textContent = flow.lets ? t.connect : t.connectThis;
    switch (step.is) {
      case "opening":
        return [this.p(t.opening), this.back()];
      case "checking":
        return [this.p(t.checking), this.back()];
      case "code":
        return this.code(step);
      case "confirm": {
        title.textContent = this.confirmTitle(step);
        const takes = step.direction === "take" && step.count > 0;
        return [
          this.p(t.shares),
          takes ? this.p(t.adds(step.count)) : undefined,
          step.asAdmin ? this.p(t.admin) : undefined,
          this.p(t.same, "dim"),
          this.p(step.value, "value"),
          this.el("div", {},
            this.button("yes", t.yes, () => flow.confirm(), "main"),
            this.button("no", t.no, () => flow.decline()),
          ),
          takes && this.button("replace", t.replace, () =>
            this.sure({ text: t.replaceSure(step.count, this.sync.isRestorable), yes: t.replaceYes, run: async () => void flow.confirm(false) })),
        ];
      }
      case "waiting":
        return [this.p(t.waiting(step.other || t.unnamed)), this.p(step.value, "value"), this.back()];
      case "copying": {
        const { progress } = this.status;
        return [this.p(t.copying), progress && this.progress(progress.done, progress.of)];
      }
      case "done":
        return [
          this.p(step.state !== "current" ? t.doneLater : this.isFirst ? t.created : t.done(step.count)),
          this.button("done", t.close, () => this.go("home"), "main"),
        ];
      case "restored":
        return [
          this.p(t.restored),
          this.el("div", {}, this.back(), this.button("yes", t.restoredYes, () => flow.acceptRestored())),
        ];
      case "failed":
        return [
          this.p(t.trouble[step.trouble], "bad"),
          step.trouble === "failed" && step.error ? this.p(step.error.message, "dim") : undefined,
          this.el("div", {},
            this.button("retry", t.retry, () => this.connect(this.isFirst), "main"),
            step.trouble === "two vaults" && this.button("combine", t.combine, () => this.combine()),
            this.back(),
          ),
        ];
    }
  }

  private code(step: Extract<Step, { is: "code" }>): Child[] {
    const { texts: t, flow, remote } = this;
    const { code } = step;
    const asks = isAsking(step);
    const submit = () => {
      if (this.typed.trim()) void flow.enter(this.typed.trim());
    };
    const shown = code && this.el("div", {},
      picture(code.matrix, t.qr),
      code.digits && this.el("p", { className: "value" }, this.el("span", { className: "hidden", textContent: `${t.digits}: ` }), code.digits),
      this.p(t.codeHelp, "dim"),
      !remote && this.copy(code.link),
    );
    const enter = this.el("div", {});
    if (remote && !asks) {
      const digits = this.typed.replace(/(...)(?=.)/g, "$1-") || "–";
      const entry = this.el("div", { className: "entry value", textContent: digits });
      entry.setAttribute("aria-label", t.enter);
      const pad = this.el("div", { className: "pad" },
        ...["1", "2", "3", "4", "5", "6", "7", "8", "9"].map((d) => this.button(`digit ${d}`, d, () => this.type(d))),
        this.button("erase", "⌫", () => this.type(null)),
        this.button("digit 0", "0", () => this.type("0")),
        this.button("go", "→", submit),
      );
      (pad.children[9] as HTMLElement).setAttribute("aria-label", t.erase);
      (pad.children[11] as HTMLElement).setAttribute("aria-label", t.go);
      enter.append(this.p(t.enter, "dim")!, entry, pad);
    } else {
      const input = this.el("input", { className: "entry", type: "text", value: this.typed, placeholder: asks ? "" : t.enterHint, autocomplete: "off" });
      input.spellcheck = false;
      input.setAttribute("autocapitalize", "off");
      input.dataset.name = "entry";
      input.addEventListener("input", () => (this.typed = input.value));
      input.addEventListener("keydown", (event) => {
        if (event.key !== "Enter") return;
        // Otherwise it also presses the button that has the focus after this.
        event.preventDefault();
        submit();
      });
      enter.append(this.el("label", {}, asks ? t.password : code ? t.enter : t.codeOnlyEnter, input));
      const camera = typeof navigator.mediaDevices?.getUserMedia === "function";
      enter.append(this.button("go", t.go, submit, "main"));
      if (camera) enter.append(this.button("scan", t.scan, () => this.go("scan")));
    }
    const check = this.el("input", { type: "checkbox", checked: this.asAdmin });
    check.dataset.name = "admin";
    check.addEventListener("change", () => {
      this.asAdmin = check.checked;
      flow.start(this.asAdmin);
    });
    const told = step.trouble ? t.trouble[step.trouble] : step.isRenewed ? t.renewed : undefined;
    return [
      step.isCreated ? this.p(t.created) : undefined,
      this.p(told, step.trouble ? "bad" : "dim"),
      flow.lets && this.el("label", { className: "check" }, check, t.asAdmin),
      // A television is read from across the room, so its code leads. Elsewhere, typing is likelier.
      this.el("div", { className: `code${code ? " two" : ""}` }, ...(remote ? [shown, enter] : [enter, shown])),
      this.back(),
    ];
  }

  private copy(text: string): HTMLButtonElement | undefined {
    const { texts: t } = this;
    if (typeof navigator.clipboard?.writeText !== "function") return undefined;
    const button = this.button("copy", t.copyLink, async () => {
      await navigator.clipboard.writeText(text);
      button.textContent = t.copied;
      this.say(t.copied);
    });
    return button;
  }

  private scan(title: HTMLElement): Child[] {
    const { texts: t } = this;
    title.textContent = t.scan;
    const video = this.el("video", { muted: true, autoplay: true });
    video.setAttribute("playsinline", "");
    const told = this.p(t.scanning)!;
    void this.film(video).then(
      (text) => {
        if (text === undefined || this.view !== "scan") return;
        this.go("connect");
        void this.flow.enter(text);
      },
      () => {
        told.textContent = t.noCamera;
        this.say(t.noCamera);
        video.remove();
      },
    );
    return [told, video, this.back("connect")];
  }

  /** What the first QR code in front of the camera says. Undefined if the user ends it. */
  private async film(video: HTMLVideoElement): Promise<string | undefined> {
    this.endCamera();
    let ended = false;
    this.endCamera = () => (ended = true);
    const stream = await navigator.mediaDevices.getUserMedia({ video: { facingMode: "environment" }, audio: false });
    try {
      const { default: decodeQR } = await import("qr/decode.js");
      video.srcObject = stream;
      const canvas = document.createElement("canvas");
      while (!ended) {
        await new Promise((resolve) => setTimeout(resolve, 100));
        const { videoWidth, videoHeight } = video;
        if (!videoWidth) continue;
        const scale = Math.min(1, 800 / Math.max(videoWidth, videoHeight));
        canvas.width = Math.round(videoWidth * scale);
        canvas.height = Math.round(videoHeight * scale);
        const context = canvas.getContext("2d")!;
        context.drawImage(video, 0, 0, canvas.width, canvas.height);
        try {
          return decodeQR(context.getImageData(0, 0, canvas.width, canvas.height));
        } catch {
          // There is none in this picture.
        }
      }
      return undefined;
    } finally {
      for (const track of stream.getTracks()) track.stop();
    }
  }

  private recent(title: HTMLElement): Child[] {
    const { texts: t, sync } = this;
    title.textContent = t.recent;
    const recent = sync.recent(30);
    const points = sync.points();
    const about = (r: Recent) => {
      const [first] = r.changes;
      if (!first) return points.some((p) => p.atMs <= r.atMs) ? `${t.tooMuch} ${t.lookEarlier}` : t.tooMuch;
      const { collection, id, before, after } = first;
      const fields = sync.collection(collection).get(id)?.fields;
      const name = this.describe(collection, id, fields ?? { ...after, ...before });
      const what = r.why === "replaced" ? t.lost : !before ? t.added : !after ? t.deleted : t.changed;
      const more = r.changes.length > 1 ? ` ${t.more(r.changes.length - 1)}` : "";
      return `${name}${more}: ${what}`;
    };
    return [
      recent.length === 0 ? this.p(t.recentNone) : undefined,
      recent.length > 0 && this.el("ul", {}, ...recent.map((r) => {
        const text = about(r);
        const label = r.why === "replaced" ? t.bringBack : t.undo;
        const undo = this.button(`undo ${r.id}`, label, async () => {
          await this.during(t.opening, () => sync.undo(r.id));
        });
        undo.setAttribute("aria-label", `${label}: ${text}`);
        const when = new Date(r.atMs).toLocaleString(this.language);
        return this.el("li", {}, this.el("span", {}, text, this.el("br"), this.el("span", { className: "dim", textContent: when })), r.changes.length > 0 && undo);
      })),
      this.back(),
    ];
  }

  private when({ atMs, why }: RestorePoint): string {
    const before = this.texts.before[why];
    return `${new Date(atMs).toLocaleString(this.language)}${before && `, ${before}`}`;
  }

  private points(title: HTMLElement): Child[] {
    const { texts: t, sync } = this;
    title.textContent = t.earlier;
    const points = sync.points();
    return [
      this.p(points.length > 0 ? t.earlierHelp : t.earlierNone),
      points.length > 0 && this.el("ul", {}, ...points.map((point) => {
        const when = this.when(point);
        const look = this.button(`point ${point.id}`, t.look, () => {
          this.point = point;
          this.left.clear();
          this.shown = MANY;
          this.go("point");
        });
        look.setAttribute("aria-label", `${t.look}: ${when}`);
        return this.el("li", {}, this.el("span", {}, when), look);
      })),
      this.back(),
    ];
  }

  private difference(title: HTMLElement): Child[] {
    const { texts: t, sync, point, left } = this;
    title.textContent = point ? this.when(point) : t.earlier;
    let all: Difference[] = [];
    try {
      if (point) all = sync.differences(point.id);
    } catch {
      // It made room for newer ones meanwhile.
    }
    if (!point || all.length === 0) return [this.p(t.noDifference), this.back("points")];
    const wanted = all.filter((d) => !left.has(keyOf(d)));
    const row = (d: Difference) => {
      const key = keyOf(d);
      const check = this.el("input", { type: "checkbox", checked: !left.has(key) });
      check.dataset.name = `want ${key}`;
      check.addEventListener("change", () => {
        if (check.checked) left.delete(key);
        else left.add(key);
        this.draw();
      });
      const what = !d.now ? t.comesBack : !d.then ? t.goesAway : t.changesBack;
      const name = this.describe(d.collection, d.id, d.then ?? d.now ?? {});
      return this.el("li", {}, this.el("label", { className: "check" }, check, `${name}: ${what}`));
    };
    const restore = () =>
      this.during(t.opening, async () => {
        const count = await sync.restore(point.id, wanted);
        this.notice = t.restoredItems(count);
        this.go("home");
        this.say(this.notice);
      });
    return [
      this.p(t.restoreHelp),
      this.el("div", {},
        wanted.length > 0 && this.button("restore", t.restoreItems(wanted.length), restore, "main"),
        this.button("select", wanted.length > 0 ? t.selectNone : t.selectAll, () => {
          left.clear();
          if (wanted.length > 0) for (const d of all) left.add(keyOf(d));
          this.draw();
        }),
        this.back("points"),
      ),
      this.el("ul", {}, ...all.slice(0, this.shown).map(row)),
      all.length > this.shown && this.button("more", t.showMore, () => {
        this.shown += MANY;
        this.draw();
      }),
    ];
  }

  private recovery(title: HTMLElement): Child[] {
    const { texts: t, sync } = this;
    title.textContent = t.recovery;
    const make = async () => {
      this.lingers = !!(await sync.newRecoverySheet()).earlierLingers;
    };
    const replace = this.button("replace", t.recoveryReplace, () =>
      this.sure({ text: t.recoveryReplaceSure, yes: t.recoveryReplace, run: make }));
    if (!sync.hasRecoverySheet) {
      const first = this.button("make", t.recoveryNew, () => this.during(t.opening, make), "main");
      return [this.p(t.recoveryNone), this.el("div", {}, first, this.back())];
    }
    const sheet = sync.recoverySheet;
    if (!sheet) return [this.p(t.recoverySome), this.el("div", {}, this.back(), replace)];
    const code = this.el("div", {});
    void import("qr").then(({ default: encodeQR }) => {
      code.appendChild(picture(encodeQR(sheet.link, "raw", { ecc: "medium", border: 2 }), t.recovery));
    });
    return [
      this.p(t.recoveryHelp),
      code,
      this.p(sheet.code, "value"),
      this.p(new URL(sheet.link).origin, "dim"),
      this.lingers ? this.p(t.recoveryLingers, "bad") : undefined,
      this.el("div", {}, this.button("done", t.close, () => this.go("home"), "main"), replace),
    ];
  }

  private file(title: HTMLElement): Child[] {
    const { texts: t, sync, exported, preview } = this;
    title.textContent = t.file;
    if (exported) {
      const save = () => {
        const url = URL.createObjectURL(new Blob([exported.file as Uint8Array<ArrayBuffer>], { type: "application/octet-stream" }));
        const date = new Date().toISOString().slice(0, 10);
        this.el("a", { href: url, download: `${sync.session.app}-${date}.age` }).click();
        setTimeout(() => URL.revokeObjectURL(url), 60_000);
      };
      return [
        this.p(t.exportHelp),
        this.p(exported.passphrase, "value"),
        this.el("div", {}, this.button("save", t.save, save, "main"), this.button("done", t.close, () => this.go("home"))),
      ];
    }
    if (preview) {
      const different = preview.different + preview.deletedHere;
      const apply = async (all: boolean) => {
        if (!(await this.during(t.opening, () => preview.apply(all)))) return;
        this.notice = t.imported;
        this.go("home");
        this.say(t.imported);
      };
      return [
        this.p(t.importNew(preview.added)),
        preview.same > 0 ? this.p(t.importSame(preview.same), "dim") : undefined,
        different > 0 ? this.p(t.importDifferent(different)) : undefined,
        this.el("div", {},
          this.button("add", t.importAdd, () => apply(false), "main"),
          different > 0 && this.button("all", t.importAll, () => apply(true)),
          this.back(),
        ),
      ];
    }
    const { chosen, passphrase } = this;
    const open = () => {
      const file = chosen.files?.[0];
      const text = passphrase.value.trim();
      if (!file || !text) return;
      void this.during(t.opening, async () => {
        this.preview = await sync.previewImport(new Uint8Array(await read(file)), text);
      });
    };
    const make = () =>
      this.during(t.opening, async () => {
        this.exported = await sync.export();
      });
    return [
      this.button("export", t.export, make, "main"),
      this.el("h3", { textContent: t.import }),
      this.el("label", {}, t.import, chosen),
      this.el("label", {}, t.passphrase, passphrase),
      this.el("div", {}, this.button("open", t.open, open), this.back()),
    ];
  }
}

/** Blob.arrayBuffer is newer than the oldest engines. */
const read = (file: Blob) =>
  new Promise<ArrayBuffer>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(reader.result as ArrayBuffer);
    reader.onerror = () => reject(reader.error);
    reader.readAsArrayBuffer(file);
  });

/** A page that forbids inline styles still allows this, where the browser has it. */
function addStyle(root: ShadowRoot): void {
  try {
    const sheet = new CSSStyleSheet();
    sheet.replaceSync(STYLE);
    root.adoptedStyleSheets = [sheet];
  } catch {
    const style = document.createElement("style");
    style.textContent = STYLE;
    root.appendChild(style);
  }
}

function picture(matrix: readonly (readonly boolean[])[], label: string): SVGElement {
  const SVG = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(SVG, "svg");
  svg.setAttribute("viewBox", `0 0 ${matrix.length} ${matrix.length}`);
  svg.setAttribute("class", "qr");
  svg.setAttribute("role", "img");
  svg.setAttribute("aria-label", label);
  svg.setAttribute("shape-rendering", "crispEdges");
  let path = "";
  matrix.forEach((row, y) => row.forEach((dark, x) => dark && (path += `M${x} ${y}h1v1h-1z`)));
  const dots = document.createElementNS(SVG, "path");
  dots.setAttribute("d", path);
  dots.setAttribute("fill", "#000");
  svg.appendChild(dots);
  return svg;
}

/** Number keys of remote controls that report no `key`. */
const digitOf = (code: number): string | undefined =>
  code >= 48 && code <= 57 ? String(code - 48) : code >= 96 && code <= 105 ? String(code - 96) : undefined;

function nearest(from: HTMLElement, all: readonly HTMLElement[], x: number, y: number): HTMLElement | undefined {
  const middle = (e: HTMLElement) => {
    const { left, right, top, bottom } = e.getBoundingClientRect();
    return { x: (left + right) / 2, y: (top + bottom) / 2, left, right, top, bottom };
  };
  const a = middle(from);
  let best: HTMLElement | undefined;
  let least = Infinity;
  for (const candidate of all) {
    if (candidate === from) continue;
    const b = middle(candidate);
    const ahead = x !== 0 ? (x > 0 ? b.left - a.right : a.left - b.right) : y > 0 ? b.top - a.bottom : a.top - b.bottom;
    if (ahead < -1) continue;
    const aside =
      x !== 0 ? Math.max(0, b.top - a.bottom, a.top - b.bottom) : Math.max(0, b.left - a.right, a.left - b.right);
    const off = x !== 0 ? Math.abs(a.y - b.y) : Math.abs(a.x - b.x);
    const distance = Math.max(ahead, 0) + 4 * aside + off / 4;
    if (distance < least) [best, least] = [candidate, distance];
  }
  return best;
}
