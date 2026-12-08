<script lang="ts">
  import type { PluginSettingsSection } from "../protocol/PluginSettingsSection";
  import type { PluginSettingValue } from "../protocol/PluginSettingValue";
  import PluginSettingsSectionForm from "./PluginSettingsSectionForm.svelte";

  interface Props {
    plugin: string;
    section: PluginSettingsSection;
    keys: string[];
  }

  let { plugin, section, keys }: Props = $props();
  let defaults = $state<Record<string, PluginSettingValue>>();
</script>

<fieldset>
  <legend>{section.label}</legend>
  <PluginSettingsSectionForm {plugin} {section} heading="Default" ondefaultsave={(values) => defaults = values} />
  {#each keys as key (key)}
    <PluginSettingsSectionForm {plugin} {section} catalogueKey={key} heading={key} {defaults} />
  {/each}
</fieldset>

<style>
  fieldset { min-width: 0; margin: 14px 0; padding: 4px 14px; border: 1px solid var(--ink); overflow-wrap: anywhere; }
  legend { font-family: var(--font-mono); font-size: 11px; padding: 0 6px; }
</style>
