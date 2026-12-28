<!--
  The tools an agent's definition names that the agent is not given, each
  with every rule that withholds it and what a person would change to give it.
-->
<script lang="ts">
  import type { ToolWithoutEffect } from "../protocol/ToolWithoutEffect";
  import type { ToolWithoutEffectReason } from "../protocol/ToolWithoutEffectReason";
  import { settingsLabels } from "../protocol/settings-labels";

  interface Props {
    tools: ToolWithoutEffect[];
  }

  let { tools }: Props = $props();

  const reasons: Record<ToolWithoutEffectReason, string> = {
    not_allowed: `missing at the start. To include it, add it to ${settingsLabels["tools.allow"]} under Settings → Tools.`,
    denied: `denied by ${settingsLabels["tools.deny"]} under Settings → Tools.`,
    withheld_by_file: "missing at the start. Check the allow and deny rules in the topic’s or agent’s configuration file.",
    installation_bundle: `one of the ${settingsLabels["tools.bundles"]} under Settings → Tools, which an agent cannot be allowed by bundle name — list its tools individually.`,
  };

  // A name is listed once for each rule that has to change.
  const rulesByName = $derived(
    tools.reduce((rules, { name, reason }) => rules.set(name, [...(rules.get(name) ?? []), reasons[reason]]), new Map<string, string[]>()),
  );
</script>

<ul>
  {#each rulesByName as [name, rules] (name)}
    <li><code>{name}</code>: {rules.join(" Also ")}</li>
  {/each}
</ul>

<style>
  ul {
    margin: 0;
    padding-left: 1.25rem;
  }
</style>
