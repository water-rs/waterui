// The half of the bridge that Rust tests cannot see.
//
// `bridge.js` and `state.js` are injected into every page by every backend, and
// nothing in the Rust suite executes them. Three separate total breaks shipped
// behind a green test run before this file existed:
//
//   * every reply crossed as base64, so `await waterui.invoke(...)` resolved to
//     a base64 string instead of the value the handler returned;
//   * `bridge.js` froze the `waterui` object and `state.js` then tried to add
//     `state` and `watch` to it, which throws — so mirrored state was
//     unreachable from a page for as long as the feature had existed;
//   * integers past 2^53 lost their low bits in both directions.
//
// Each of those is one assertion here. Cargo does not execute the injected
// JavaScript, so run `bun test` on this directory whenever `src/js/` changes.

import { beforeEach, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const JS = new URL("../../src/js/", import.meta.url).pathname;
const source = (name) => readFileSync(JS + name, "utf8");

/// A page with the real scripts in it, and a spy on what reaches the native side.
function loadPage() {
  const sent = [];
  const context = {
    __wateruiSend: (envelope) => sent.push(JSON.parse(envelope)),
  };
  // The scripts install onto `globalThis`, so each page gets a fresh one.
  const run = new Function(
    "globalThis",
    `${source("bridge.js")}\n${source("state.js")}\nreturn globalThis;`,
  );
  const page = run(context);
  return { page, sent, waterui: page.waterui };
}

/// The reply a backend evaluates once a handler has answered. Its shape is
/// asserted on the Rust side in `bridge.rs`; this is the other end of it.
const resolve = (page, id, payload) => page.__wateruiResolve(id, true, payload);
const reject = (page, id, message) => page.__wateruiResolve(id, false, { message });

describe("invoke", () => {
  let page;
  let sent;
  let waterui;
  beforeEach(() => ({ page, sent, waterui } = loadPage()));

  test("resolves with the value a handler returned, not its base64", async () => {
    const reply = waterui.invoke("greet", { name: "Lexo" });
    resolve(page, sent[0].id, { json: { text: "Hi Lexo" } });
    expect(await reply).toEqual({ text: "Hi Lexo" });
  });

  test("resolves bytes as a Uint8Array", async () => {
    const reply = waterui.invoke("read", "/a.txt");
    resolve(page, sent[0].id, { b64: "AQID" });
    expect(await reply).toEqual(new Uint8Array([1, 2, 3]));
  });

  test("a handler with nothing to say resolves null, not an empty string", async () => {
    const reply = waterui.invoke("reset");
    resolve(page, sent[0].id, { json: null });
    expect(await reply).toBeNull();
  });

  test("a failure rejects with an Error carrying the message", async () => {
    const reply = waterui.invoke("save", {});
    reject(page, sent[0].id, "disk full");
    expect(reply).rejects.toThrow("disk full");
  });

  test("failed calls release their callbacks without losing an outstanding reply", async () => {
    let pending;
    class Requests extends Map {
      constructor() {
        super();
        pending = this;
      }
    }
    const failure = new Error("send failed");
    const context = vm.createContext({
      Map: Requests,
      __wateruiSend(envelope) {
        const request = JSON.parse(envelope);
        if (request.name === "fail") throw failure;
        sent.push(request);
      },
    });
    vm.runInContext(source("bridge.js"), context);
    const bridge = context.waterui;
    const held = bridge.invoke("hold");
    const cyclic = {};
    cyclic.self = cyclic;
    await expect(bridge.invoke("encode", cyclic)).rejects.toThrow();
    expect(pending.size).toBe(1);
    await expect(bridge.invoke("fail")).rejects.toBe(failure);
    expect(pending.size).toBe(1);
    expect(sent).toHaveLength(1);
    resolve(context, sent[0].id, { json: "done" });
    expect(await held).toBe("done");
    expect(pending.size).toBe(0);
  });

  test("the transport can reply before send returns", async () => {
    page.__wateruiSend = (envelope) => resolve(page, JSON.parse(envelope).id, { json: 42 });
    expect(await waterui.invoke("immediate")).toBe(42);
  });

  test("sends JSON payloads as JSON and binary ones as base64", () => {
    waterui.invoke("save", { a: 1 });
    expect(sent[0]).toMatchObject({ name: "save", json: { a: 1 } });
    expect(sent[0].b64).toBeUndefined();

    waterui.invoke("upload", new Uint8Array([0, 1, 2]));
    expect(sent[1].b64).toBe("AAEC");
    expect(sent[1].json).toBeUndefined();
  });

  test("gives each call its own id", () => {
    waterui.invoke("a");
    waterui.invoke("b");
    expect(sent[0].id).not.toBe(sent[1].id);
  });

  // Page script can reach `__wateruiResolve`, so a stray call must not surface
  // as an unhandled exception or settle somebody else's promise.
  test("ignores a reply for an id it is not waiting on", async () => {
    const reply = waterui.invoke("greet", {});
    expect(() => resolve(page, 9999, { json: 1 })).not.toThrow();
    resolve(page, sent[0].id, { json: "ok" });
    expect(await reply).toBe("ok");
  });

  test("ignores a second reply for the same call", async () => {
    const reply = waterui.invoke("greet", {});
    resolve(page, sent[0].id, { json: "first" });
    expect(() => resolve(page, sent[0].id, { json: "second" })).not.toThrow();
    expect(await reply).toBe("first");
  });
});

/// Declares `fields` — `[key, value, writable]` — and applies the first reply
/// carrying their values, which is what makes a document ready.
function seedReply(page, fields) {
  const changes = {};
  for (const [key, value, writable] of fields) {
    page.__wateruiState.declare(key, writable);
    changes[key] = { v: value, e: 0, w: writable };
  }
  page.__wateruiState.apply(changes);
}

describe("mirrored state", () => {
  let page;
  let sent;
  let waterui;
  beforeEach(() => {
    ({ page, sent, waterui } = loadPage());
    seedReply(page, [
      ["theme", "light", true],
      ["doubled", 4, false],
    ]);
  });

  // `bridge.js` used to freeze `waterui`, which made `state.js` throw while
  // installing these two — so both were absent from every page.
  test("is reachable at all", () => {
    expect(waterui.state).toBeDefined();
    expect(typeof waterui.watch).toBe("function");
  });

  test("reads locally without crossing the boundary", () => {
    expect(waterui.state.theme).toBe("light");
    expect(sent).toHaveLength(0);
  });

  test("a write updates locally and is sent on", () => {
    waterui.state.theme = "dark";
    expect(waterui.state.theme).toBe("dark");
    expect(sent[0]).toMatchObject({
      name: "__wateruiSetState",
      json: { key: "theme", value: "dark", epoch: 0 },
    });
  });

  test("a derived value refuses assignment", () => {
    expect(() => {
      waterui.state.doubled = 9;
    }).toThrow(TypeError);
  });

  // A typo that silently created a property is what the Proxy exists to catch.
  test("an unknown key is refused rather than invented", () => {
    expect(() => waterui.state.thmee).toThrow(ReferenceError);
    expect(() => {
      waterui.state.thmee = "dark";
    }).toThrow(ReferenceError);
    expect(() => waterui.watch("thmee", () => {})).toThrow(ReferenceError);
  });

  test("a patch from Rust updates the value and its epoch", () => {
    page.__wateruiState.apply({ theme: { v: "dark", e: 7 } });
    expect(waterui.state.theme).toBe("dark");
    waterui.state.theme = "sepia";
    expect(sent[0].json.epoch).toBe(7);
  });

  test("watchers fire on both a local write and a patch, until unsubscribed", () => {
    const seen = [];
    const stop = waterui.watch("theme", (value) => seen.push(value));
    waterui.state.theme = "dark";
    page.__wateruiState.apply({ theme: { v: "sepia", e: 1 } });
    stop();
    page.__wateruiState.apply({ theme: { v: "ignored", e: 2 } });
    expect(seen).toEqual(["dark", "sepia"]);
  });

  // Unsubscribe owns a registration, not a callback slot: deliveries run
  // over a snapshot, so cancel or subscribe inside a call never reorders
  // what this notification still owes.
  describe.each([["local"], ["patch"]])("watcher ownership (%s)", (mode) => {
    const change = (value) => {
      if (mode === "local") {
        waterui.state.theme = value;
      } else {
        page.__wateruiState.apply({ theme: { v: value, e: 1, w: true } });
      }
    };

    test("a watcher that unsubscribes itself stops only its own calls", () => {
      const seen = [];
      const stopA = waterui.watch("theme", (value) => {
        seen.push(["A", value]);
        stopA();
      });
      waterui.watch("theme", (value) => seen.push(["B", value]));
      waterui.watch("theme", (value) => seen.push(["C", value]));

      change("dark");
      change("sepia");
      expect(seen).toEqual([
        ["A", "dark"],
        ["B", "dark"],
        ["C", "dark"],
        ["B", "sepia"],
        ["C", "sepia"],
      ]);
    });

    test("cancelling a later watcher before its turn skips only it", () => {
      const seen = [];
      let stopB;
      waterui.watch("theme", (value) => {
        seen.push(["A", value]);
        // Idempotent: the second call is a no-op, not a fresh removal.
        stopB();
        stopB();
      });
      stopB = waterui.watch("theme", (value) => seen.push(["B", value]));
      waterui.watch("theme", (value) => seen.push(["C", value]));

      change("dark");
      // A registration cancelled mid-delivery must not be invoked, and
      // removing it must not move a still-active callback past the loop.
      expect(seen).toEqual([
        ["A", "dark"],
        ["C", "dark"],
      ]);
      change("sepia");
      expect(seen).toEqual([
        ["A", "dark"],
        ["C", "dark"],
        ["A", "sepia"],
        ["C", "sepia"],
      ]);
    });

    test("a watcher registered during a notification starts on the next one", () => {
      const seen = [];
      let added = false;
      waterui.watch("theme", (value) => {
        seen.push(["A", value]);
        if (!added) {
          added = true;
          waterui.watch("theme", (next) => seen.push(["B", next]));
        }
      });
      change("dark");
      // A registration made inside a delivery belongs to the next one.
      expect(seen).toEqual([["A", "dark"]]);
      change("sepia");
      expect(seen).toEqual([
        ["A", "dark"],
        ["A", "sepia"],
        ["B", "sepia"],
      ]);
      change("third");
      expect(seen).toEqual([
        ["A", "dark"],
        ["A", "sepia"],
        ["B", "sepia"],
        ["A", "third"],
        ["B", "third"],
      ]);
    });

    test("two handles on the same callback unsubscribe independently", () => {
      const seen = [];
      const callback = (value) => seen.push(value);
      const stopFirst = waterui.watch("theme", callback);
      const stopSecond = waterui.watch("theme", callback);

      change("dark");
      expect(seen).toEqual(["dark", "dark"]);

      stopFirst();
      stopFirst(); // already inactive — not a second removal
      change("sepia");
      expect(seen).toEqual(["dark", "dark", "sepia"]);

      stopSecond();
      change("third");
      expect(seen).toEqual(["dark", "dark", "sepia"]);
    });
  });

  // A patch used to hand watchers the raw wire value while the mirror held the
  // revived one, so `waterui.state.id` was a BigInt and the watcher argument
  // was `{__wateruiBigInt: "…"}` — arithmetic in a watcher silently operated on
  // an object.
  test("a watcher receives the same revived value the mirror holds", () => {
    const BIG = "9007199254740993";
    page.__wateruiState.apply({ id: { v: 1, e: 0, w: true } });
    let observed;
    waterui.watch("id", (value) => {
      observed = value;
    });
    page.__wateruiState.apply({ id: { v: { __wateruiBigInt: BIG }, e: 1, w: true } });
    expect(observed).toBe(BigInt(BIG));
    expect(observed).toBe(waterui.state.id);
  });

  // A reply is self-sufficient: a key the document never saw declared still
  // gets its property, or every read of that key throws for the life of the
  // page.
  test("a patch defines a key the document never saw declared", () => {
    expect(() => waterui.state.locale).toThrow(ReferenceError);
    page.__wateruiState.apply({ locale: { v: "en", e: 3, w: true } });
    expect(waterui.state.locale).toBe("en");

    // And the writability the patch carried is honoured.
    waterui.state.locale = "fr";
    expect(waterui.state.locale).toBe("fr");
  });

  test("a patch that defines a read-only key refuses assignment", () => {
    page.__wateruiState.apply({ derived: { v: 4, e: 1, w: false } });
    expect(waterui.state.derived).toBe(4);
    expect(() => {
      waterui.state.derived = 9;
    }).toThrow(TypeError);
  });
});

// No value is part of injected text: a document holds nothing until its
// first reply, and says so rather than making a value up.
describe("the ready boundary", () => {
  let page;
  let sent;
  let waterui;
  beforeEach(() => {
    ({ page, sent, waterui } = loadPage());
    page.__wateruiState.declare("theme", true);
    page.__wateruiState.declare("doubled", false);
  });

  test("a declared key cannot be read or assigned before the first reply", () => {
    expect(() => waterui.state.theme).toThrow("waterui.ready");
    expect(() => {
      waterui.state.theme = "dark";
    }).toThrow("waterui.ready");
    expect(sent).toHaveLength(0);
    // Read-only stays the first thing a derived key says.
    expect(() => {
      waterui.state.doubled = 9;
    }).toThrow(TypeError);
  });

  test("an unknown key is still refused, not deferred", () => {
    expect(() => waterui.state.thmee).toThrow(ReferenceError);
    expect(() => waterui.watch("thmee", () => {})).toThrow(ReferenceError);
  });

  test("the first reply makes every key readable and resolves `ready`", async () => {
    let settled = false;
    waterui.ready.then(() => {
      settled = true;
    });
    await Promise.resolve();
    expect(settled).toBe(false);

    page.__wateruiState.apply({
      theme: { v: "light", e: 0, w: true },
      doubled: { v: 4, e: 0, w: false },
    });
    await waterui.ready;
    expect(settled).toBe(true);
    expect(waterui.state.theme).toBe("light");
    expect(waterui.state.doubled).toBe(4);
  });

  test("a watcher registered before the first reply hears its value", () => {
    const seen = [];
    waterui.watch("theme", (value) => {
      // Every value of the reply has landed before any watcher runs.
      seen.push([value, waterui.state.doubled]);
    });
    page.__wateruiState.apply({
      theme: { v: "light", e: 0, w: true },
      doubled: { v: 4, e: 0, w: false },
    });
    expect(seen).toEqual([["light", 4]]);
  });

  test("`ready` cannot be replaced by page script", () => {
    const ready = waterui.ready;
    expect(() => {
      "use strict";
      waterui.ready = Promise.resolve();
    }).toThrow(TypeError);
    expect(waterui.ready).toBe(ready);
  });
});

// A handler can still be awaiting when the page navigates, and its reply is
// then evaluated in the next document. Ids restarted from the same low numbers
// in every document, so such a reply could settle an unrelated call with
// another call's value.
describe("replies that arrive after a navigation", () => {
  test("a stale reply does not settle a call in the next document", async () => {
    const first = loadPage();
    const firstCall = first.waterui.invoke("slow", {});
    const staleId = first.sent[0].id;

    // The page navigates: a fresh document, a fresh bridge.
    const second = loadPage();
    let settled = false;
    const secondCall = second.waterui.invoke("other", {});
    secondCall.then(() => {
      settled = true;
    });

    // The handler from the first document finally answers.
    second.page.__wateruiResolve(staleId, true, { json: "from the old document" });
    await Promise.resolve();
    expect(settled).toBe(false);

    // The call this document actually made still settles normally.
    second.page.__wateruiResolve(second.sent[0].id, true, { json: "mine" });
    expect(await secondCall).toBe("mine");

    // Sanity: the ids really are drawn from different ranges.
    expect(second.sent[0].id).not.toBe(staleId);
    void firstCall;
  });
});

describe("WPE isolated transport", () => {
  // The transport ships with the `waterui-browser-wpe` package from
  // water-rs/browsers; the caller names the checkout the lockfile pins
  // (`.github/actions/checkout-browsers`, or `cargo metadata`'s manifest
  // directory of `waterui-browser-wpe` locally).
  const wpePackage = process.env.WATERUI_BROWSER_WPE_DIR;
  if (!wpePackage) {
    throw new Error(
      "WATERUI_BROWSER_WPE_DIR must name the waterui-browser-wpe package directory",
    );
  }
  const transport = readFileSync(`${wpePackage}/src/transport.js`, "utf8");

  function loadWpePage() {
    const context = vm.createContext({ atob: globalThis.atob, btoa: globalThis.btoa });
    vm.runInContext(
      `${source("bridge.js")}
       globalThis.__wateruiNativeSend = function () {
         return new Promise(function (resolve, reject) {
           globalThis.__reply = { resolve: resolve, reject: reject };
         });
       };
       ${transport}`,
      context,
    );
    return context;
  }

  test("settles JSON and binary replies in the sending document", async () => {
    const page = loadWpePage();
    const json = vm.runInContext(`waterui.invoke("json")`, page);
    page.__reply.resolve(JSON.stringify({ ok: true, payload: { json: { answer: 42 } } }));
    await expect(json).resolves.toEqual({ answer: 42 });

    const bytes = vm.runInContext(`waterui.invoke("bytes")`, page);
    page.__reply.resolve(JSON.stringify({ ok: true, payload: { b64: "AAEC" } }));
    await expect(bytes).resolves.toEqual(new Uint8Array([0, 1, 2]));
  });

  test("rejects handler failures delivered through the native promise", async () => {
    const page = loadWpePage();
    const reply = vm.runInContext(`waterui.invoke("failure")`, page);
    page.__reply.reject("handler failed");
    await expect(reply).rejects.toThrow("handler failed");
  });

  test("captures the resolver for both outcomes before a pending reply", async () => {
    const page = loadWpePage();
    const fulfilled = vm.runInContext(`waterui.invoke("fulfilled")`, page);
    const fulfilledReply = page.__reply;
    const rejected = vm.runInContext(`waterui.invoke("rejected")`, page);
    const rejectedReply = page.__reply;
    const replacementCalls = [];
    const originalResolve = page.__wateruiResolve;
    page.__wateruiResolve = (...args) => {
      replacementCalls.push(args);
      return originalResolve(...args);
    };
    const fulfilledResult = fulfilled.then(
      (value) => ({ status: "resolved", value }),
      (error) => ({ status: "rejected", message: String(error) }),
    );
    const rejectedResult = rejected.then(
      (value) => ({ status: "resolved", value }),
      (error) => ({ status: "rejected", message: String(error) }),
    );

    fulfilledReply.resolve(
      JSON.stringify({ ok: true, payload: { json: "original resolver" } }),
    );
    rejectedReply.reject("original rejection");

    expect(await fulfilledResult).toEqual({
      status: "resolved",
      value: "original resolver",
    });
    expect(await rejectedResult).toEqual({
      status: "rejected",
      message: "Error: original rejection",
    });
    expect(replacementCalls).toHaveLength(0);
  });
});

// Rust never sends state unasked: the document keeps one pull open and Rust
// answers it. These drive that loop from the page's side.
describe("pulling mirrored state", () => {
  /// A page at `origin` whose `pageshow` listeners can be fired by hand.
  function loadPulledPage(origin = "https://app.waterui.dev") {
    const sent = [];
    const listeners = [];
    const reported = [];
    const context = {
      __wateruiSend: (envelope) => sent.push(JSON.parse(envelope)),
      addEventListener: (type, listener) => listeners.push([type, listener]),
      location: { origin, protocol: new URL(origin).protocol },
      reportError: (error) => reported.push(error),
    };
    context.top = context;
    const run = new Function(
      "globalThis",
      `${source("bridge.js")}\n${source("state.js")}\nreturn globalThis;`,
    );
    const page = run(context);
    const pageshow = (persisted) => {
      for (const [type, listener] of listeners) {
        if (type === "pageshow") {
          listener({ persisted });
        }
      }
    };
    return { page, sent, pageshow, reported };
  }

  /// Runs the seed `StateDeclarations::seed_script` renders for `data`.
  const seed = (page, data) =>
    new Function("globalThis", `${source("seed.js")}(${JSON.stringify(data)});`)(page);

  const pulls = (sent) => sent.filter((envelope) => envelope.name === "__wateruiPullState");
  const flush = () => new Promise((resolve) => setTimeout(resolve, 0));
  const answer = (page, envelope, cursor, changes) =>
    page.__wateruiResolve(envelope.id, true, { json: { cursor, changes } });

  test("the seed declares every key, carries no value, and pulls for every key", async () => {
    const { page, sent } = loadPulledPage();
    seed(page, { rules: ["https://app.waterui.dev"], fields: [["count", true]] });
    expect(Object.keys(page.waterui.state)).toEqual(["count"]);
    expect(() => page.waterui.state.count).toThrow("waterui.ready");
    expect(pulls(sent).map((envelope) => envelope.json)).toEqual([{ since: null }]);

    answer(page, pulls(sent)[0], 4, { count: { v: 7, e: 4, w: true } });
    await page.waterui.ready;
    expect(page.waterui.state.count).toBe(7);
    expect(pulls(sent).map((envelope) => envelope.json)).toEqual([
      { since: null },
      { since: 4 },
    ]);
  });

  test("a document with no keys is ready without pulling", async () => {
    const { page, sent } = loadPulledPage();
    seed(page, { rules: ["https://app.waterui.dev"], fields: [] });
    await page.waterui.ready;
    expect(sent).toEqual([]);
  });

  test("a failed first pull rejects `ready` instead of inventing values", async () => {
    const { page, sent } = loadPulledPage();
    seed(page, { rules: ["*"], fields: [["count", true]] });
    page.__wateruiResolve(pulls(sent)[0].id, false, { message: "no state here" });
    await expect(page.waterui.ready).rejects.toThrow("no state here");
    expect(() => page.waterui.state.count).toThrow("waterui.ready");
  });

  test("the seed does nothing in a document outside the rules", () => {
    const { page, sent } = loadPulledPage("https://www.google.com");
    seed(page, { rules: ["https://app.waterui.dev"], fields: [["count", true]] });
    expect(Object.keys(page.waterui.state)).toEqual([]);
    expect(sent).toEqual([]);
  });

  test("the seed does nothing in a sub-frame, even of an admitted origin", () => {
    const { page, sent } = loadPulledPage();
    page.top = {};
    seed(page, { rules: ["*"], fields: [["count", true]] });
    expect(Object.keys(page.waterui.state)).toEqual([]);
    expect(sent).toEqual([]);
  });

  test("local files are admitted by protocol, every origin by `*`", () => {
    const local = loadPulledPage("file:///tmp/index.html");
    seed(local.page, { rules: ["file:"], fields: [["n", false]] });
    expect(Object.keys(local.page.waterui.state)).toEqual(["n"]);

    const any = loadPulledPage("https://anywhere.example");
    seed(any.page, { rules: ["*"], fields: [["n", false]] });
    expect(Object.keys(any.page.waterui.state)).toEqual(["n"]);
  });

  /// Seeds `count` and answers the first pull with `value` at `cursor`.
  async function readyAt(page, sent, cursor, value) {
    seed(page, { rules: ["*"], fields: [["count", true]] });
    answer(page, pulls(sent)[0], cursor, { count: { v: value, e: cursor, w: true } });
    await page.waterui.ready;
  }

  test("a reply applies its changes and the next pull asks from its cursor", async () => {
    const { page, sent } = loadPulledPage();
    await readyAt(page, sent, 0, 0);
    const seen = [];
    page.waterui.watch("count", (value) => seen.push(value));

    answer(page, pulls(sent)[1], 3, { count: { v: 5, e: 3, w: true } });
    await flush();
    expect(page.waterui.state.count).toBe(5);
    expect(seen).toEqual([5]);
    expect(pulls(sent).map((envelope) => envelope.json)).toEqual([
      { since: null },
      { since: 0 },
      { since: 3 },
    ]);
  });

  test("an empty reply, sent when a navigation starts, pulls again from the same cursor", async () => {
    const { page, sent } = loadPulledPage();
    await readyAt(page, sent, 2, 0);
    answer(page, pulls(sent)[1], 2, {});
    await flush();
    expect(pulls(sent).map((envelope) => envelope.json)).toEqual([
      { since: null },
      { since: 2 },
      { since: 2 },
    ]);
  });

  test("a watcher that throws is reported and stops neither the others nor the loop", async () => {
    const { page, sent, reported } = loadPulledPage();
    await readyAt(page, sent, 0, 0);
    const seen = [];
    page.waterui.watch("count", () => {
      throw new Error("broken watcher");
    });
    page.waterui.watch("count", (value) => seen.push(value));

    answer(page, pulls(sent)[1], 1, { count: { v: 1, e: 1, w: true } });
    await flush();
    expect(reported.map((error) => error.message)).toEqual(["broken watcher"]);
    expect(seen).toEqual([1]);

    answer(page, pulls(sent)[2], 2, { count: { v: 2, e: 2, w: true } });
    await flush();
    expect(page.waterui.state.count).toBe(2);
    expect(seen).toEqual([1, 2]);
    expect(pulls(sent).map((envelope) => envelope.json)).toEqual([
      { since: null },
      { since: 0 },
      { since: 1 },
      { since: 2 },
    ]);
  });

  test("a back/forward-cache restore asks for every key and ignores the old loop", async () => {
    const { page, sent, pageshow } = loadPulledPage();
    await readyAt(page, sent, 1, 1);
    const frozen = pulls(sent)[1];

    pageshow(false);
    expect(pulls(sent)).toHaveLength(2);

    pageshow(true);
    const restored = pulls(sent)[2];
    expect(restored.json).toEqual({ since: null });
    // The restored document still holds the values it was frozen with.
    expect(page.waterui.state.count).toBe(1);

    // The frozen document's pull is answered late; it belongs to a loop that
    // no longer runs, so it changes nothing and asks for nothing.
    answer(page, frozen, 2, { count: { v: 2, e: 2, w: true } });
    await flush();
    expect(page.waterui.state.count).toBe(1);
    expect(pulls(sent)).toHaveLength(3);

    answer(page, restored, 3, { count: { v: 3, e: 3, w: true } });
    await flush();
    expect(page.waterui.state.count).toBe(3);
    expect(pulls(sent)[3].json).toEqual({ since: 3 });
  });
});

describe("integers a JavaScript number cannot hold", () => {
  const BIG = "9007199254740993";
  let page;
  let sent;
  let waterui;
  beforeEach(() => ({ page, sent, waterui } = loadPage()));

  test("survive the first reply, a patch, and being written back", () => {
    seedReply(page, [["id", { __wateruiBigInt: BIG }, true]]);
    expect(waterui.state.id).toBe(BigInt(BIG));

    page.__wateruiState.apply({ id: { v: { __wateruiBigInt: "123456789012345678" }, e: 1 } });
    expect(waterui.state.id).toBe(123456789012345678n);

    waterui.state.id = BigInt(BIG);
    expect(sent[0].json.value).toEqual({ __wateruiBigInt: BIG });
  });

  test("survive a handler reply, nested anywhere in it", async () => {
    const reply = waterui.invoke("sizeOf", { path: "/a" });
    resolve(page, sent[0].id, { json: { sizes: [{ bytes: { __wateruiBigInt: BIG } }] } });
    expect((await reply).sizes[0].bytes).toBe(BigInt(BIG));
  });

  // Tagging follows the value, so ordinary numbers must stay ordinary or page
  // arithmetic breaks on values that were never at risk.
  test("leave ordinary numbers alone", async () => {
    seedReply(page, [["small", 42, true]]);
    expect(waterui.state.small).toBe(42);

    const reply = waterui.invoke("count");
    resolve(page, sent[0].id, { json: { n: 7 } });
    expect((await reply).n).toBe(7);
  });
});
