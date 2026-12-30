// Generated `waterui` module declarations from `waterui_meta_ts_catalog`.

import type { WateruiModifiers, JSX } from "./jsx-runtime";
export type { JSX, WateruiModifiers };
export type Element = JSX.Element;

export type EqualsFn<T> = false | ((previous: T, next: T) => boolean);
export interface SignalOptions<T> {
  equals?: EqualsFn<T>;
}
export interface Accessor<T> {
  (): T;
  map<U>(f: (value: T) => U): Accessor<U>;
  peek(): T;
}
export interface Signal<T> extends Accessor<T> {
set(value: T | ((previous: T) => T)): void;
update(f: (previous: T) => T): void;
[Symbol.iterator](): IterableIterator<[Accessor<T>, (value: T | ((previous: T) => T)) => void]>;
}
export type MaybeReactive<T> = T | Accessor<T> | Signal<T>;
export interface Owner { readonly __brand: "waterui.owner"; }
export declare function createSignal<T>(initial: T, options?: SignalOptions<T>): Signal<T>;
export declare function createMemo<T>(compute: (previous: T | undefined) => T, options?: SignalOptions<T>): Accessor<T>;
export declare function createEffect(fn: (previous: unknown) => void): void;
export declare function createRoot<T>(fn: (dispose: () => void) => T): T;
export declare function createScope<T>(fn: (dispose: () => void) => T): T;
export declare function onCleanup(fn: () => void): void;
export declare function getOwner(): Owner | null;
export declare function runWithOwner<T>(owner: Owner | null, fn: () => T): T;
export declare function untrack<T>(fn: () => T): T;
export declare function batch<T>(fn: () => T): T;
export declare function isSignal(value: unknown): value is Signal<unknown>;
export declare function isMemo(value: unknown): value is Accessor<unknown>;
export declare function isAccessor(value: unknown): boolean;
export type Store<T> = T;
export interface SetStore<T> {
  (producer: (store: Store<T>) => void | T): void;
  (...args: unknown[]): void;
}
export declare function createStore<T extends object>(initial: T): [Store<T>, SetStore<T>];

export interface Resource<T> extends Accessor<T | undefined> {
  readonly loading: boolean;
  readonly error: unknown;
}
export interface ResourceActions {
  refetch(): void;
}
export type AbsentSource = undefined | null | false;
export declare function createResource<S, T>(source: () => S | AbsentSource, fetcher: (source: S) => T | PromiseLike<T>): [Resource<T>, ResourceActions];
export declare function createResource<S, T>(source: S | AbsentSource, fetcher: (source: S) => T | PromiseLike<T>): [Resource<T>, ResourceActions];

export type TextArgValue = string | number | bigint;
export type TextArg = TextArgValue | (() => TextArgValue) | Accessor<TextArgValue>;
export interface LocalizedText {
  readonly key: string;
  readonly args?: Readonly<Record<string, TextArg>>;
}
export declare function t(strings: TemplateStringsArray, ...values: TextArg[]): LocalizedText;
export declare function t(key: string, args?: Readonly<Record<string, TextArg>>): LocalizedText;

export interface Color {
  red: number;
  green: number;
  blue: number;
  headroom: number;
  opacity: number;
}
export interface Theme {
  colorScheme: "light" | "dark";
  foreground?: Color;
  background?: Color;
  surface?: Color;
  surfaceVariant?: Color;
  border?: Color;
  accent?: Color;
  mutedForeground?: Color;
  tertiaryForeground?: Color;
  disabledForeground?: Color;
  accentForeground?: Color;
  accentContainer?: Color;
  tertiary?: Color;
  tertiaryContainer?: Color;
  selectionContainer?: Color;
  selectionForeground?: Color;
  unemphasizedSelection?: Color;
  error?: Color;
  errorForeground?: Color;
}
export interface Locale {
  identifier: string;
  languageCode: string;
  textDirection: "ltr" | "rtl";
}
export declare function useTheme(): Accessor<Theme>;
export declare function useLocale(): Accessor<Locale>;

export interface ShowProps<T> {
  when: MaybeReactive<T>;
  fallback?: Element | (() => Element);
  children?: Element | ((item: Accessor<NonNullable<T>>) => Element);
}
export declare function Show<T>(props: ShowProps<T>): Element;
export type Key = string | number | bigint | boolean;
export type ForProps<T> = {
  each: MaybeReactive<readonly T[]>;
  children: (item: T, index: Accessor<number>) => Element;
} & ([T] extends [Key] ? { by?: (item: T) => Key } : { by: (item: T) => Key });
export declare function For<T>(props: ForProps<T>): Element;
export interface SuspenseProps {
  fallback?: Element | (() => Element);
  children?: Element | (() => Element);
}
export declare function Suspense(props: SuspenseProps): Element;
export type BoxProps = {
  children: Element;
} & WateruiModifiers;
export declare function Box(props: BoxProps): Element;
export declare function Fragment(props: { children?: unknown }): Element;
export declare function spreadProps<P extends object>(props: P): P;
