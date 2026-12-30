// Generated `waterui/jsx-runtime` declarations from `waterui_meta_ts_catalog`.

import type { Accessor, LocalizedText, MaybeReactive, Signal } from "./index";

export type Element = { readonly __brand: "waterui.element" };
export type Children = Element | readonly Children[] | null | undefined | false;
export type LabelChildren = Element | string | LocalizedText | Accessor<string | null | undefined> | Accessor<LocalizedText | null | undefined> | (() => string | LocalizedText | null | undefined) | readonly LabelChildren[];
export type TextChildren = string | number | bigint | LocalizedText | Accessor<string | number | bigint | LocalizedText | null | undefined> | (() => string | number | bigint | LocalizedText | null | undefined) | readonly TextChildren[];

export interface WateruiModifiers {
  /**
   * Modifier attributes apply in written order, left to right; reordering them changes the result.
   * Insets around the view.
   */
  padding?: boolean | number;
}

/** Stacks its children top to bottom. */
export interface VStackProps extends WateruiModifiers {
  spacing?: MaybeReactive<number> | (() => number) | null;
  children?: Children;
}

/** Displays styled text. */
export interface TextProps extends WateruiModifiers {
  content: MaybeReactive<string> | (() => string);
}

export declare namespace JSX {
  export type Element = import("./jsx-runtime").Element;
  export interface ElementChildrenAttribute { children: {}; }
  export interface IntrinsicAttributes {}
  export interface IntrinsicElements {
    /** Stacks its children top to bottom. */
    VStack: VStackProps;
    /** Displays styled text. */
    Text: TextProps;
  }
}

export declare function Fragment(props: { children?: Children }): Element;
export declare function spreadProps<P extends object>(props: P): P;
export declare function jsx(type: unknown, props: unknown): Element;
export declare const jsxs: typeof jsx;
export declare function jsxDEV(type: unknown, props: unknown, key?: unknown, isStaticChildren?: boolean, source?: unknown, self?: unknown): Element;
