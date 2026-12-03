<script lang="ts">
  import RuntimeSettingsFields from "./RuntimeSettingsFields.svelte";
  import type { RuntimeRefusals } from "../../runtime-settings";
  import type { SettingsResponse } from "../../types";
  import { checkSpeechModel } from "../../api/workflows";
  interface Props {
    settings: SettingsResponse;
    onsave: () => Promise<boolean>;
    saving: boolean;
    refusals: RuntimeRefusals;
  }
  let { settings = $bindable(), onsave, saving, refusals }: Props = $props();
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
        result = { model, error: false, message: `Speech model ${model} is working.` };
      } catch (error) {
        result = { model, error: true, message: error instanceof Error ? error.message : "Speech model check failed. Check the model and default provider, then try again." };
      }
    } finally {
      checking = false;
    }
  }
</script>

<p class="prereq">Voice speaks to the default provider's endpoint, which must use the OpenAI protocol and serve the audio models named here. Leave a model empty to turn that capability off.</p>
<RuntimeSettingsFields panel="voice" bind:settings {refusals} disabled={checking || saving} />
<div class="field"><div class="key">Speech check<small>Requests a short audio sample from the speech model named above.</small></div><div class="val speech">
  <button type="button" class="btn" disabled={checking || saving || !settings.voice.speech_model} onclick={checkSpeech}>{checking ? "Checking speech…" : "Check speech model"}</button>
  <small>The check saves these settings and requests a short audio sample from the default provider. Provider charges may apply.</small>
  {#if result && result.model === settings.voice.speech_model}
    <p class="feedback" class:error={result.error} role={result.error ? "alert" : "status"}>{result.message}</p>
  {/if}
</div></div>

<style>
  .prereq { margin: 0 0 12px; color: var(--ink-soft); font-size: 13px; line-height: 1.55; }
  .speech { flex-direction: column; align-items: flex-start; }
  .feedback { margin: 0; }
  .feedback.error { color: var(--error); }
</style>
