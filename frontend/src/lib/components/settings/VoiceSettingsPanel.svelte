<script lang="ts">
  import { SETTINGS_LABELS } from "../../settings-labels";
  import type { SettingsResponse } from "../../types";
  import { checkSpeechModel } from "../../api/workflows";
  interface Props {
    settings: SettingsResponse;
    onsave: () => Promise<boolean>;
    saving: boolean;
  }
  let { settings = $bindable(), onsave, saving }: Props = $props();
  let checking = $state(false);
  let result = $state<{ model: string; error: boolean; message: string } | null>(null);
  function changed(): void { settings = { ...settings }; }
  function setModel(key: "transcription_model" | "speech_model", value: string): void {
    result = null;
    settings.voice = { ...settings.voice, [key]: value.trim() || null };
    changed();
  }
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
<div class="field"><div class="key">{SETTINGS_LABELS["voice.transcription_model"]}<small>Model id sent with speech-to-text requests, such as whisper-1.</small></div><div class="val"><input type="text" class="text" aria-label={SETTINGS_LABELS["voice.transcription_model"]} disabled={checking || saving} value={settings.voice.transcription_model ?? ""} oninput={(event) => setModel("transcription_model", event.currentTarget.value)} placeholder="Not set" autocomplete="off"/></div></div>
<div class="field"><div class="key">{SETTINGS_LABELS["voice.speech_model"]}<small>Model id sent with text-to-speech requests, such as tts-1.</small></div><div class="val speech"><input type="text" class="text" aria-label={SETTINGS_LABELS["voice.speech_model"]} disabled={checking || saving} value={settings.voice.speech_model ?? ""} oninput={(event) => setModel("speech_model", event.currentTarget.value)} placeholder="Not set" autocomplete="off"/>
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
