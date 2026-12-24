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
    not_allowed: `not allowed on this installation. To allow it, name it in ${settingsLabels["tools.allow"]} under Settings → Tools.`,
    denied: `withheld by ${settingsLabels["tools.deny"]} under Settings → Tools.`,
    withheld_by_file: "withheld by the tool rules in the configuration file of this topic or agent.",
    installation_bundle: `one of the ${settingsLabels["tools.bundles"]} under Settings → Tools, which an agent's own list cannot use. The agent needs the tools named one by one.`,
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
