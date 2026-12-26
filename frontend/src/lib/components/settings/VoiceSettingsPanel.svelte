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
        result = { model, error: false, message: `Speech model ${model} responded.` };
      } catch (error) {
        result = { model, error: true, message: error instanceof Error ? error.message : "Speech model did not respond. Check the model name and voice provider, then try again." };
      }
    } finally {
      checking = false;
    }
  }
</script>

<p class="settings-group-lead">Uses an OpenAI-compatible provider for speech and transcription. Leave Voice provider blank if you only have one OpenAI-compatible provider. Leave a model blank to disable that feature.</p>
<RuntimeSettingsFields panel="voice" bind:settings {refusals} {choices} disabled={checking || saving} />
<div class="setting"><div class="setting-text">Test speech model<small>Saves settings and requests a short audio sample from the speech model. Your provider may charge for this.</small></div><div class="setting-control stack">
  <button type="button" class="btn" disabled={checking || saving || !settings.voice.speech_model} onclick={checkSpeech}>{checking ? "Testing…" : "Test speech model"}</button>
  {#if result && result.model === settings.voice.speech_model}
    <p class={["notice", result.error ? "error" : "success"]} role={result.error ? "alert" : "status"}><span>{result.message}</span></p>
  {/if}
</div></div>
