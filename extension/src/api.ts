// The part of the browsers' extension interface that is used here. Chrome and Firefox agree on it.

export interface Alarm {
  name: string;
}

interface Event<A extends unknown[], R = void> {
  addListener(heard: (...args: A) => R): void;
}

interface Api {
  runtime: {
    id: string;
    getURL(path: string): string;
    getPlatformInfo(): Promise<{ os: string }>;
    sendMessage(message: unknown): Promise<unknown>;
    openOptionsPage(): Promise<void>;
    onMessage: Event<[message: unknown, sender: { id?: string }, respond: (answer: unknown) => void], true | undefined>;
    onStartup: Event<[]>;
    onInstalled: Event<[]>;
  };
  alarms: {
    create(name: string, when: { delayInMinutes: number; periodInMinutes?: number }): Promise<void> | void;
    get(name: string): Promise<Alarm | undefined>;
    clear(name: string): Promise<boolean>;
    onAlarm: Event<[Alarm]>;
  };
  storage: {
    local: {
      get(name: string): Promise<Record<string, unknown>>;
      set(values: Record<string, unknown>): Promise<void>;
    };
  };
  permissions: {
    contains(wanted: { origins: string[] }): Promise<boolean>;
    /** Only in answer to a click. */
    request(wanted: { origins: string[] }): Promise<boolean>;
  };
  tabs: {
    query(which: { active: true; currentWindow: true }): Promise<{ url?: string; title?: string }[]>;
  };
  i18n: { getMessage(name: string, values?: string[]): string; getUILanguage(): string };
}

const { browser, chrome } = globalThis as unknown as { browser?: Api; chrome: Api };
export const api: Api = browser ?? chrome;
