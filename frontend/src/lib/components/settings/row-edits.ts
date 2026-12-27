import type { Effort } from "../../protocol/Effort";
import type { EffortCapability } from "../../protocol/EffortCapability";

// Edits that live outside the settings document until a person applies
// them. They belong to this Settings page, across tabs and refreshes.
export const ROW_EDITS = Symbol("Settings row edits");

export interface RowEdits {
  efforts: Record<string, {
    kind: EffortCapability["control"];
    levels: Effort[];
    canDisable: boolean;
    minimum?: number;
    maximum?: number;
  }>;
  manualModels: Record<string, string>;
  bundleNames: Record<string, string>;
  bundleHeld: (name: string) => boolean;
  discardBundle: (name: string) => void;
}
