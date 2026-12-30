// Asynchronous values, and the boundary that waits for them.
//
// A resource is a signal fed by a promise. Reading one that has not produced
// its first value registers it with the nearest `<Suspense>`, found through
// the owner chain exactly as a context is; the boundary is pending while any
// registered resource is.
//
// Registration happens on the read and not on creation, so a resource created
// above a boundary suspends the subtree that uses it rather than the one that
// declared it.

import { getHost, toSignal } from "./host.js";
import {
  batch,
  comparatorOf,
  createContext,
  createEffect,
  createMemo,
  createSignal,
  getOwner,
  onCleanup,
  readOnlyAccessor,
  untrack,
  useContext,
} from "./signals.js";

/** The nearest `<Suspense>` boundary. */
export const SuspenseContext = createContext(null);

/** The pending state of one `<Suspense>`: how many resources it waits for. */
export function createBoundary() {
  const waiting = createSignal(0);
  return {
    pending: createMemo(() => waiting() > 0),
    enter: () => waiting.update((count) => count + 1),
    leave: () => waiting.update((count) => count - 1),
  };
}

function isAbsent(source) {
  return source === undefined || source === null || source === false;
}

function describe(error) {
  return error instanceof Error ? `${error}\n${error.stack ?? ""}`.trimEnd() : String(error);
}

/**
 * Creates a resource: a value `fetcher(source)` produces asynchronously.
 *
 * `source` is any reactive input. The fetcher runs once for its current value
 * and again whenever it changes; `undefined`, `null` and `false` mean there is
 * nothing to fetch yet. Only the latest run is applied, so a slow answer to an
 * earlier source never replaces a newer one.
 *
 * Returns `[resource, { refetch }]`. `resource()` is the last value produced,
 * `undefined` before the first; it keeps that value while a later run is in
 * flight and when one fails. `resource.loading` and `resource.error` are
 * tracked reads of the current run. A failure whose `error` nothing has read
 * is reported through the host rather than lost.
 */
export function createResource(source, fetcher) {
  if (typeof fetcher !== "function") {
    throw new TypeError("createResource(source, fetcher) requires a fetcher function");
  }
  const input = toSignal(source);
  const value = createSignal(undefined);
  const loading = createSignal(false);
  const error = createSignal(undefined);
  const boundaries = new Set();
  let run = 0;
  let resolved = false;
  let errorObserved = false;

  // Always the last write of a batch: by then the readers have been marked
  // with the new value, so one that goes on to read another pending resource
  // registers it before the boundary asks whether anything is outstanding.
  const finish = () => {
    loading.set(false);
    for (const boundary of boundaries) {
      boundary.leave();
    }
    boundaries.clear();
  };

  const succeed = (id, next) => {
    if (id !== run) {
      return;
    }
    batch(() => {
      resolved = true;
      value.set(() => next);
      finish();
    });
  };

  const fail = (id, reason) => {
    if (id !== run) {
      return;
    }
    const failure = reason ?? new Error("a resource's fetcher rejected without a reason");
    batch(() => {
      error.set(() => failure);
      finish();
    });
    if (!errorObserved) {
      getHost().report(`a resource failed and nothing reads its \`error\`: ${describe(failure)}`);
    }
  };

  const load = (current) => {
    run += 1;
    const id = run;
    if (isAbsent(current)) {
      batch(() => {
        error.set(undefined);
        finish();
      });
      return;
    }
    batch(() => {
      error.set(undefined);
      loading.set(true);
    });
    let result;
    try {
      result = untrack(() => fetcher(current));
    } catch (reason) {
      fail(id, reason);
      return;
    }
    if (typeof result?.then === "function") {
      result.then(
        (next) => succeed(id, next),
        (reason) => fail(id, reason),
      );
    } else {
      succeed(id, result);
    }
  };

  createEffect(() => {
    load(input());
  });
  if (getOwner() !== null) {
    onCleanup(() => {
      run += 1;
      batch(finish);
    });
  }

  const resource = readOnlyAccessor(
    () => {
      if (!resolved && loading.peek()) {
        const boundary = useContext(SuspenseContext);
        if (boundary !== null && !boundaries.has(boundary)) {
          boundaries.add(boundary);
          boundary.enter();
        }
      }
      return value();
    },
    value.peek,
    comparatorOf(value),
  );
  Object.defineProperties(resource, {
    loading: { get: () => loading() },
    error: {
      get: () => {
        errorObserved = true;
        return error();
      },
    },
  });
  return [resource, { refetch: () => load(input.peek()) }];
}
