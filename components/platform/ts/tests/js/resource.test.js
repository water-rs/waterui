// createResource and the `<Suspense>` boundary that waits for it, against the
// reference host.

import { beforeEach, describe, expect, test } from "bun:test";
import { installHost, subscribe, uninstallHost } from "../../src/js/host.js";
import { Show, Suspense } from "../../src/js/components.js";
import { jsx } from "../../src/js/jsx-runtime.js";
import { createResource } from "../../src/js/resource.js";
import { createRoot, createSignal, onCleanup } from "../../src/js/signals.js";
import { createFakeHost } from "./fake-host.js";

let host;
beforeEach(() => {
  uninstallHost();
  host = createFakeHost();
  installHost(host);
});

/** A fetcher whose runs the test settles by hand. */
function controlled() {
  const runs = [];
  const fetcher = (source) =>
    new Promise((resolve, reject) => runs.push({ source, resolve, reject }));
  return { runs, fetcher };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

/** A leaf that reads its content the way the native side does. */
function text(content) {
  subscribe(content, () => {});
  content();
  return jsx("Text", { children: content });
}

describe("createResource", () => {
  test("holds the last value across runs and reports the current one", async () => {
    const { runs, fetcher } = controlled();
    const id = createSignal(1);
    const [user] = createRoot(() => createResource(id, fetcher));
    expect([user(), user.loading]).toEqual([undefined, true]);
    runs[0].resolve("one");
    await settle();
    expect([user(), user.loading]).toEqual(["one", false]);
    id.set(2);
    expect([user(), user.loading, runs[1].source]).toEqual(["one", true, 2]);
    runs[1].resolve("two");
    await settle();
    expect(user()).toBe("two");
  });

  test("ignores an earlier run that settles after a later one", async () => {
    const { runs, fetcher } = controlled();
    const id = createSignal(1);
    const [user] = createRoot(() => createResource(id, fetcher));
    id.set(2);
    runs[1].resolve("two");
    await settle();
    runs[0].resolve("one");
    await settle();
    expect(user()).toBe("two");
  });

  test("fetches nothing for an absent source", () => {
    const { runs, fetcher } = controlled();
    const id = createSignal(undefined);
    const [user, { refetch }] = createRoot(() => createResource(id, fetcher));
    refetch();
    expect([runs.length, user.loading]).toEqual([0, false]);
    id.set(0);
    expect(runs.length).toBe(1);
  });

  test("a failure is readable and refetch clears it", async () => {
    const { runs, fetcher } = controlled();
    const [user, { refetch }] = createRoot(() => createResource("me", fetcher));
    expect(user.error).toBe(undefined);
    runs[0].reject(new Error("offline"));
    await settle();
    expect([user(), user.loading, user.error.message]).toEqual([undefined, false, "offline"]);
    expect(host.reports).toEqual([]);
    refetch();
    expect([user.loading, user.error]).toEqual([true, undefined]);
    runs[1].resolve("me");
    await settle();
    expect(user()).toBe("me");
  });

  test("a failure nothing reads is reported", async () => {
    createRoot(() =>
      createResource("me", () => {
        throw new Error("offline");
      }),
    );
    expect(host.reports.length).toBe(1);
    expect(host.reports[0]).toContain("offline");
  });

  test("a disposed resource drops its answer", async () => {
    const { runs, fetcher } = controlled();
    let dispose;
    const [user] = createRoot((d) => {
      dispose = d;
      return createResource("me", fetcher);
    });
    dispose();
    runs[0].resolve("late");
    await settle();
    expect(user()).toBe(undefined);
  });
});

describe("Suspense", () => {
  const loading = () => jsx("Text", { children: "loading" });

  test("presents the fallback until the resource its children read resolves", async () => {
    const { runs, fetcher } = controlled();
    const log = [];
    const slot = createRoot(() => {
      const [user] = createResource("me", fetcher);
      return jsx(Suspense, {
        fallback: () => {
          onCleanup(() => log.push("fallback disposed"));
          return loading();
        },
        children: () => text(() => user()),
      });
    });
    expect(slot.branch.handle.children).toEqual(["loading"]);
    runs[0].resolve("me");
    await settle();
    expect(slot.branch).toBe(slot.content);
    expect(log).toEqual(["fallback disposed"]);
  });

  test("a resource created inside the children suspends them too", async () => {
    const { runs, fetcher } = controlled();
    const slot = createRoot(() =>
      jsx(Suspense, {
        fallback: loading,
        children: () => {
          const [user] = createResource("me", fetcher);
          return text(() => user());
        },
      }),
    );
    expect(slot.branch).not.toBe(slot.content);
    runs[0].resolve("me");
    await settle();
    expect(slot.branch).toBe(slot.content);
    expect(runs.length).toBe(1);
  });

  test("waits for a resource first read once another resolved", async () => {
    const first = controlled();
    const second = controlled();
    const slot = createRoot(() => {
      const [user] = createResource("me", first.fetcher);
      const [team] = createResource(user, second.fetcher);
      return jsx(Suspense, {
        fallback: loading,
        children: () => text(() => (user() ? team() : undefined)),
      });
    });
    first.runs[0].resolve("me");
    await settle();
    expect(slot.branch).not.toBe(slot.content);
    second.runs[0].resolve("us");
    await settle();
    expect(slot.branch).toBe(slot.content);
  });

  test("a failure ends the wait", async () => {
    const { runs, fetcher } = controlled();
    let shown;
    const slot = createRoot(() => {
      const [user] = createResource("me", fetcher);
      return jsx(Suspense, {
        fallback: loading,
        children: () => {
          text(() => user());
          shown = jsx(Show, { when: () => user.error, children: () => text(() => "failed") });
          return shown;
        },
      });
    });
    runs[0].reject(new Error("offline"));
    await settle();
    expect(slot.branch).toBe(slot.content);
    expect(shown.branch).not.toBe(null);
    expect(host.reports).toEqual([]);
  });

  test("the inner boundary waits, the outer one does not", () => {
    const { fetcher } = controlled();
    let inner;
    const outer = createRoot(() => {
      const [user] = createResource("me", fetcher);
      return jsx(Suspense, {
        fallback: loading,
        children: () => {
          inner = jsx(Suspense, { fallback: loading, children: () => text(() => user()) });
          return inner;
        },
      });
    });
    expect(outer.branch).toBe(outer.content);
    expect(inner.branch).not.toBe(inner.content);
  });

  test("a refetch keeps the children on screen", async () => {
    const { runs, fetcher } = controlled();
    let again;
    const slot = createRoot(() => {
      const [user, { refetch }] = createResource("me", fetcher);
      again = refetch;
      return jsx(Suspense, { fallback: loading, children: () => text(() => user()) });
    });
    runs[0].resolve("me");
    await settle();
    again();
    expect(runs.length).toBe(2);
    expect(slot.branch).toBe(slot.content);
  });
});
