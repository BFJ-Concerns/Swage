<script lang="ts">
  import type { PluginSettingsSection } from "../protocol/PluginSettingsSection";
  import PluginSettingsSectionForm from "./PluginSettingsSectionForm.svelte";

  interface Props {
    plugin: string;
    section: PluginSettingsSection;
    keys: string[];
    completionModels: string[];
  }

  let { plugin, section, keys, completionModels }: Props = $props();
  // Counts saves of the default, so each catalogue key re-reads the values
  // the gateway now resolves for it.
  let defaultSaves = $state(0);
</script>

<fieldset>
  <legend>{section.label}</legend>
  <PluginSettingsSectionForm {plugin} {section} {completionModels} heading="Default" onsave={() => defaultSaves += 1} />
  {#each keys as key (key)}
    <PluginSettingsSectionForm {plugin} {section} {completionModels} catalogueKey={key} heading={key} refresh={defaultSaves} />
  {/each}
</fieldset>

<style>
  fieldset {
    min-width: 0;
    margin: var(--space-3) 0;
    padding: 0 0 0 var(--space-4);
    border: 0;
    border-left: var(--border);
    overflow-wrap: anywhere;
  }

  legend {
    padding: 0;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    font-weight: 600;
  }
</style>
