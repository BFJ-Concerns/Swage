<script lang="ts">
  import type { PluginSettingsSection } from "../protocol/PluginSettingsSection";
  import PluginSettingsSectionForm from "./PluginSettingsSectionForm.svelte";

  interface Props {
    plugin: string;
    section: PluginSettingsSection;
    keys: string[];
  }

  let { plugin, section, keys }: Props = $props();
  // Counts saves of the default, so each catalogue key re-reads the values
  // the gateway now resolves for it.
  let defaultSaves = $state(0);
</script>

<fieldset>
  <legend>{section.label}</legend>
  <PluginSettingsSectionForm {plugin} {section} heading="Default" onsave={() => defaultSaves += 1} />
  {#each keys as key (key)}
    <PluginSettingsSectionForm {plugin} {section} catalogueKey={key} heading={key} refresh={defaultSaves} />
  {/each}
</fieldset>

<style>
  fieldset { min-width: 0; margin: 14px 0; padding: 4px 14px; border: 1px solid var(--ink); overflow-wrap: anywhere; }
  legend { font-family: var(--font-mono); font-size: 11px; padding: 0 6px; }
</style>
