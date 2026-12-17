// Generated from compiled artifact contract cd78eaddaaa0d588 for src/views/promo.tsx.
import type { Accessor, Element, Signal } from "waterui";

export interface Badge {
  label: string;
  count: number;
}
export type Tier = { kind: "Free" } | { kind: "Pro"; value: { seats: number } };

export interface Props {
  badge: Badge;
  tier: Tier;
  title: Accessor<string>;
  enabled: Signal<boolean>;
  onSelect: (arg0: Tier) => void;
}

export type ModuleDefaultExport = (props: Props) => Element;
