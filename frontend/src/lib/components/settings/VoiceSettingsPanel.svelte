<script lang="ts">
  import RuntimeSettingsFields from "./RuntimeSettingsFields.svelte";
  import type { RuntimeRefusals } from "../../runtime-settings";
  import type { SettingsResponse } from "../../types";
  import type { SettingsChoicesResponse } from "../../settings-choices";
  import { checkSpeechModel } from "../../api/workflows";
  interface Props {
    settings: SettingsResponse;
    onsave: () => Promise<boolean>;
    saving: boolean;
    refusals: RuntimeRefusals;
    /** What the installation offers for the voice provider and its models; null until it has been read. */
    choices?: SettingsChoicesResponse | null;
  }
  let { settings = $bindable(), onsave, saving, refusals, choices = null }: Props = $props();
  let checking = $state(false);
  let result = $state<{ model: string; error: boolean; message: string } | null>(null);
  async function checkSpeech(): Promise<void> {
    if (checking || saving) return;
    checking = true;
    result = null;
    try {
      if (!(await onsave())) return;
      const model = settings.voice.speech_model;
      if (!model) return;
      try {
        await checkSpeechModel();
        result = { model, error: false, message: `The speech model ${model} answered.` };
      } catch (error) {
        result = { model, error: true, message: error instanceof Error ? error.message : "The speech model did not answer. Check its name and the voice provider, then try again." };
      }
    } finally {
      checking = false;
    }
  }
</script>

<p class="settings-group-lead">Voice uses the voice provider named here, which must speak the OpenAI protocol and serve the audio models named here. Leave it empty while only one of your providers speaks that protocol, and that one is used. Leave a model empty to switch that ability off.</p>
<RuntimeSettingsFields panel="voice" bind:settings {refusals} {choices} disabled={checking || saving} />
<div class="setting"><div class="setting-text">Check the speech model<small>Saves these settings, then asks the speech model for a short audio sample. The provider may charge for it.</small></div><div class="setting-control stack">
  <button type="button" class="btn" disabled={checking || saving || !settings.voice.speech_model} onclick={checkSpeech}>{checking ? "Checking speech…" : "Check speech model"}</button>
  {#if result && result.model === settings.voice.speech_model}
    <p class={["notice", result.error ? "error" : "success"]} role={result.error ? "alert" : "status"}><span>{result.message}</span></p>
  {/if}
</div></div>
