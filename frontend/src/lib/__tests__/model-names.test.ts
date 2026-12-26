import { describe, expect, it } from "vitest";
import { modelLabels, modelNames, modelsWithRefusedNames, nameRefusal, nameWithKey, ownName, refusedNames, shownName } from "../model-names";

const models = {
  "relay:vendor/big-model-20261001": { aliases: ["Big one", "big"], listed: { name: "Vendor Big Model" } },
  "relay:vendor/small-model": { aliases: [], listed: { name: "Vendor Small Model" } },
  "local:raw": { aliases: [] },
};

describe("what a model is called", () => {
  it("takes the person's own name over the listing's, and the listing's over the key", () => {
    expect(ownName(models["relay:vendor/big-model-20261001"])).toBe("Big one");
    expect(shownName(models["relay:vendor/big-model-20261001"])).toBe("Big one");
    expect(ownName(models["relay:vendor/small-model"])).toBeNull();
    expect(shownName(models["relay:vendor/small-model"])).toBe("Vendor Small Model");
    expect(shownName(models["local:raw"])).toBeNull();
    expect(modelNames(models)).toEqual({
      "relay:vendor/big-model-20261001": "Big one",
      "relay:vendor/small-model": "Vendor Small Model",
    });
  });

  it("shows a model by its name, by its key where it has none, and with its key beside a name two share", () => {
    const names = { a: "Fast", b: "Fast", c: "Careful" };
    expect(modelLabels(["a", "b", "c", "d"], names)).toEqual({ a: "Fast (a)", b: "Fast (b)", c: "Careful", d: "d" });
    // A name shared with a model that is not among the choices is no clash here.
    expect(modelLabels(["a", "c"], names)).toEqual({ a: "Fast", c: "Careful" });
  });

  it("keeps the key in view beside the name where both are wanted", () => {
    expect(nameWithKey("a", { a: "Fast" })).toBe("Fast (a)");
    expect(nameWithKey("b", { a: "Fast" })).toBe("b");
  });

  it("refuses a name another model has, as its key or as a name it answers to", () => {
    expect(nameRefusal(models, "local:raw", "big")).toBe("“big” is already a name of relay:vendor/big-model-20261001. Two models cannot share a name.");
    expect(nameRefusal(models, "local:raw", "relay:vendor/small-model")).toBe("“relay:vendor/small-model” is the key of another model. Two models cannot share a name.");
    expect(nameRefusal(models, "local:raw", "Mine")).toBeNull();
    // A model's own names are its own to keep.
    expect(nameRefusal(models, "relay:vendor/big-model-20261001", "big")).toBeNull();
  });

  it("counts a shared name as refused only where it was given since the last save", () => {
    const saved = { one: { aliases: ["shared"] }, two: { aliases: ["shared"] }, three: { aliases: [] } };
    expect(modelsWithRefusedNames(saved, saved)).toEqual([]);
    const edited = { ...saved, three: { aliases: ["shared"] } };
    expect(modelsWithRefusedNames(edited, saved)).toEqual(["three"]);
  });

  it("weighs a new name against what a refused model is saved with, not the name it was refused", () => {
    const saved = { a: { aliases: ["x"] }, b: { aliases: ["y"] }, c: { aliases: ["z"] } };
    // b was given c's name, so b is saved still answering to y: y is not
    // free for a, though no model's field shows it.
    const edited = { a: { aliases: ["y"] }, b: { aliases: ["z"] }, c: { aliases: ["z"] } };
    expect(refusedNames(edited, saved)).toEqual({
      b: { name: "z", reason: "“z” is already a name of c. Two models cannot share a name." },
      a: { name: "y", reason: "“y” is already a name of b. Two models cannot share a name." },
    });
    // What a save takes shares no newly given name.
    const taken: Record<string, { aliases: string[] }> = { ...edited, a: saved.a, b: saved.b };
    expect(refusedNames(taken, saved)).toEqual({});
  });

  it("lets two models exchange names once both have been typed", () => {
    const saved = { a: { aliases: ["x"] }, b: { aliases: ["y"] } };
    // Half-way, a's new name is still b's.
    expect(Object.keys(refusedNames({ a: { aliases: ["y"] }, b: { aliases: ["y"] } }, saved))).toEqual(["a"]);
    expect(refusedNames({ a: { aliases: ["y"] }, b: { aliases: ["x"] } }, saved)).toEqual({});
  });
});
