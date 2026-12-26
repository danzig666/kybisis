// Library functions missing from Chromium 68 that the client or its dependencies use.
// Import this first. The old-engine test fails if one is missing here.

declare const self: any;

if (typeof globalThis === "undefined") self.globalThis = self;

function define(target: any, name: string, value: unknown) {
  if (!(name in target)) {
    Object.defineProperty(target, name, { value, configurable: true, writable: true });
  }
}

define(Array.prototype, "flatMap", function (this: unknown[], f: (x: unknown, i: number) => unknown) {
  return ([] as unknown[]).concat(...this.map((x, i) => f(x, i)));
});
