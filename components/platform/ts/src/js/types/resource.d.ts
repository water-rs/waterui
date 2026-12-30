// Type surface for resource.js.

import type { Accessor } from "./signals.js";

/** The last value a fetcher produced, `undefined` before the first. */
export interface Resource<T> extends Accessor<T | undefined> {
  /** Whether a run of the fetcher is in flight. A tracked read. */
  readonly loading: boolean;
  /** What the latest run failed with, or `undefined`. A tracked read. */
  readonly error: unknown;
}

export interface ResourceActions {
  /** Runs the fetcher again for the current source. */
  refetch(): void;
}

/** A source that means "nothing to fetch yet". */
export type AbsentSource = undefined | null | false;

/** `source` is a signal, an accessor or a thunk: the fetcher follows it. */
export declare function createResource<S, T>(
  source: () => S | AbsentSource,
  fetcher: (source: S) => T | PromiseLike<T>,
): [Resource<T>, ResourceActions];
/** `source` is a constant. */
export declare function createResource<S, T>(
  source: S | AbsentSource,
  fetcher: (source: S) => T | PromiseLike<T>,
): [Resource<T>, ResourceActions];
