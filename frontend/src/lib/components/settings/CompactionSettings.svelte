<script module lang="ts">
  import type { CompactionThresholdConfig } from "../../protocol/CompactionThresholdConfig";

  const maxMessages = 4_294_967_295;
  const number = new Intl.NumberFormat("en-GB");

  export function thresholdRefusal(threshold: CompactionThresholdConfig | null | undefined): string | undefined {
    if (!threshold) return;
    const count = "messages" in threshold ? threshold.messages : threshold.tokens;
    const maximum = "messages" in threshold ? maxMessages : Number.MAX_SAFE_INTEGER;
    if (!Number.isSafeInteger(count) || count < 1 || count > maximum) {
      return `Enter a whole number from 1 to ${number.format(maximum)} to save this threshold.`;
    }
  }
</script>

<script lang="ts">
  import { installedProgram } from "../../installed-programs";
  import { modelLabels, modelNames } from "../../model-names";
  import { showNumber } from "../../runtime-settings";
  import type { SettingsResponse } from "../../types";
  import { offeredModelKeys } from "./offered-models";

  let { settings = $bindable(), problem }: { settings: SettingsResponse; problem?: string } = $props();
  const id = $props.id();
  const threshold = $derived(settings.context.compaction_threshold);
  const unit = $derived(!threshold ? "automatic" : "messages" in threshold ? "messages" : "tokens");
  const count = $derived(threshold && ("messages" in threshold ? threshold.messages : threshold.tokens));

  // Changing unit leaves a draft until a count is entered. Never save a
  // message count as a number of tokens, or the other way round.
  function change(choice: string, value = NaN) {
    settings.context.compaction_threshold = choice === "messages" ? { messages: value }
      : choice === "tokens" ? { tokens: value } : null;
  }

  let preview = $state("");
  const keys = $derived(offeredModelKeys(settings.models));
  const labels = $derived(modelLabels(keys, modelNames(settings.models)));
  const key = $derived(keys.includes(preview) ? preview : keys.includes(settings.default_model) ? settings.default_model : keys[0]);
  const model = $derived(settings.models[key]);
  const provider = $derived(model && settings.providers[model.provider_id]);
  const program = $derived(provider && installedProgram(provider.protocol));

  // Mirror the turn's configured limits. A request can carry a different
  // reply limit, so the preview describes the settings for this model.
  const windowSize = $derived(model?.context_window ?? model?.listed?.context_window ?? 32_768);
  const preset = $derived(model?.generation_preset ? settings.generation_presets[model.generation_preset]?.max_tokens : null);
  const limit = $derived(preset ?? model?.capabilities?.output_limit ?? model?.listed?.output_limit);
  const limitSource = $derived(preset != null ? `preset “${model.generation_preset}”`
    : model?.capabilities?.output_limit != null ? "your model settings" : "the provider’s listing");
  const fifth = $derived(Math.floor(windowSize / 5));
  const reserve = $derived(Math.min(limit ?? fifth, fifth));
  const capacity = $derived(windowSize - reserve);
  const automatic = $derived(Math.floor(capacity * 4 / 5));

  function quantity(value: number, noun = "token") {
    return `${number.format(value)} ${noun}${value === 1 ? "" : "s"}`;
  }
</script>

<div class="setting">
  <div class="setting-text">
    <label for="{id}-rule">Conversation compaction</label>
    <small id="{id}-hint">Swage summarises earlier messages to make room for new work. You can still read the full conversation. A topic or agent can set its own threshold.</small>
  </div>
  <div class="setting-control stack">
    <div class="setting-control">
      <select class="input" id="{id}-rule" aria-label="Conversation compaction" aria-describedby="{id}-hint {id}-result"
        value={unit} onchange={({ currentTarget }) => change(currentTarget.value)}>
        <option value="automatic">Automatic for each model</option>
        <option value="tokens">Set a token count</option>
        <option value="messages">Set a message count</option>
      </select>
      {#if unit !== "automatic"}
        <input class="input count" type="number" min="1" max={unit === "messages" ? maxMessages : Number.MAX_SAFE_INTEGER} step="1"
          aria-label={`Compaction threshold in ${unit}`} aria-invalid={problem ? "true" : undefined}
          aria-describedby={problem ? `${id}-error` : `${id}-result`}
          use:showNumber={Number.isNaN(count) ? undefined : count} onchange={({ currentTarget }) => change(unit, currentTarget.valueAsNumber)} />
      {/if}
      {#if problem}<small class="setting-error" role="alert" id="{id}-error">{problem}</small>{/if}
    </div>
    {#if keys.length}
      <div class="setting-control">
        <label for="{id}-model">Preview for</label>
        <select class="input" id="{id}-model" aria-label="Preview compaction for model" value={key}
          onchange={({ currentTarget }) => preview = currentTarget.value}>
          {#each keys as entry (entry)}
            <option value={entry}>{labels[entry]}{entry === settings.default_model ? " (default)" : ""}</option>
          {/each}
        </select>
      </div>
    {/if}
    <div class="setting-note" id="{id}-result" aria-live="polite">
      {#if program}
        {program.name} manages its own conversation history.
      {:else}
        {#if !threshold}
          Swage compacts above <strong>{quantity(automatic)}</strong> (80% of the {quantity(capacity)} available for input).
        {:else if !problem && count != null}
          Your threshold is <strong>{quantity(count, unit === "messages" ? "message" : "token")}</strong>.
          {#if unit === "tokens" && count > capacity}
            Swage compacts earlier on this model, above {quantity(capacity)} of input.
          {:else}
            Swage compacts when the request exceeds that threshold or {quantity(capacity)} of input, whichever comes first.
          {/if}
        {/if}
        {#if model?.context_window != null}
          Your model settings give a window of {quantity(windowSize)}.
        {:else if model?.listed?.context_window != null}
          The provider lists a window of {quantity(windowSize)}.
        {:else}
          The window is unknown. Swage uses {quantity(windowSize)} to plan compaction and lets the provider decide whether the request fits.
        {/if}
        {#if limit == null}
          With no reply limit set, Swage reserves 20% of the window ({quantity(reserve)}) for the reply.
        {:else if limit > fifth}
          The reply limit from {limitSource} is {quantity(limit)}. Swage reserves at most 20% of the window ({quantity(reserve)}) for the reply.
        {:else}
          Swage reserves {quantity(reserve)} for the reply, the limit from {limitSource}.
        {/if}
      {/if}
    </div>
  </div>
</div>

<style>
  .input { max-width: 100%; }
  .count { width: 10rem; }
</style>
