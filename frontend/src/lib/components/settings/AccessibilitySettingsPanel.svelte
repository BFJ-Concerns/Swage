<!--
  Accessibility: movement, contrast and text. Each choice applies here as it
  is made, and the gateway holds it so that every browser the person uses
  follows. Where the device already states a preference (reduced
  motion, more contrast), "Match the system" follows it, and the page says
  what the system is asking for so the choice is not a guess.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import {
    DEFAULT_DISPLAY_PREFERENCES,
    readDisplayPreferences,
    DISPLAY_PREFERENCES_CHANGED,
    type DisplayPreferences,
  } from "../../display-preferences";
  import { saveDisplayPreferences } from "../../gateway-display-preferences";

  let preferences = $state<DisplayPreferences>(readDisplayPreferences());
  let failure = $state<string | null>(null);

  // A change the gateway announces, such as one an agent made, is drawn here too.
  onMount(() => {
    const follow = (event: Event) => {
      preferences = (event as CustomEvent<DisplayPreferences>).detail;
    };
    window.addEventListener(DISPLAY_PREFERENCES_CHANGED, follow);
    return () => window.removeEventListener(DISPLAY_PREFERENCES_CHANGED, follow);
  });

  // Only the choices changed here are sent, so one this tab draws from
  // before another tab or an agent changed it is left as the gateway holds it.
  function save(change: Partial<DisplayPreferences>): void {
    preferences = { ...preferences, ...change };
    failure = null;
    saveDisplayPreferences(change).catch((error: unknown) => {
      failure = `Applied in this browser only; the gateway did not keep it: ${
        error instanceof Error ? error.message : "it could not be reached"
      }`;
    });
  }
  let systemReducesMotion = $state(false);
  let systemWantsContrast = $state(false);

  onMount(() => {
    if (typeof window.matchMedia !== "function") return;
    const motion = window.matchMedia("(prefers-reduced-motion: reduce)");
    const contrast = window.matchMedia("(prefers-contrast: more)");
    const read = () => {
      systemReducesMotion = motion.matches;
      systemWantsContrast = contrast.matches;
    };
    read();
    motion.addEventListener("change", read);
    contrast.addEventListener("change", read);
    return () => {
      motion.removeEventListener("change", read);
      contrast.removeEventListener("change", read);
    };
  });

  function set<K extends keyof DisplayPreferences>(key: K, value: DisplayPreferences[K]): void {
    save({ [key]: value });
  }

  const ACCESSIBILITY_KEYS = ["motion", "background_field", "contrast", "text_size", "text_spacing", "link_underlines"] as const;
  const changed = $derived(ACCESSIBILITY_KEYS.some((key) => preferences[key] !== DEFAULT_DISPLAY_PREFERENCES[key]));

  function reset(): void {
    const defaults: Partial<DisplayPreferences> = {};
    for (const key of ACCESSIBILITY_KEYS) (defaults[key] as string) = DEFAULT_DISPLAY_PREFERENCES[key];
    save(defaults);
  }

  const movementOff = $derived(preferences.motion === "off" || (preferences.motion === "system" && systemReducesMotion));
  const moreContrast = $derived(preferences.contrast === "more" || (preferences.contrast === "system" && systemWantsContrast));
</script>

{#snippet choice<K extends keyof DisplayPreferences>(key: K, labelId: string, options: readonly { value: DisplayPreferences[K]; label: string }[])}
  <div class="segmented" role="group" aria-labelledby={labelId}>
    {#each options as option (option.value)}
      <button type="button" aria-pressed={preferences[key] === option.value} onclick={() => set(key, option.value)}>{option.label}</button>
    {/each}
  </div>
{/snippet}

{#if failure}<p class="setting-error" role="alert">{failure}</p>{/if}

<section class="settings-group">
  <h2>Movement</h2>
  <div class="setting">
    <div class="setting-text" id="a11y-motion">Movement
      <small>Off stops everything that moves: the background pattern, surfaces that follow the pointer, and the pulse on running work. Nothing you need is shown by movement alone.</small>
    </div>
    <div class="setting-control">
      {@render choice("motion", "a11y-motion", [
        { value: "system", label: "Match the system" },
        { value: "on", label: "On" },
        { value: "off", label: "Off" },
      ])}
      <p class="setting-note" role="status">
        {#if preferences.motion === "system"}
          Your system {systemReducesMotion ? "asks for reduced motion, so movement is off." : "does not ask for reduced motion, so movement is on."}
        {:else}
          Movement is {movementOff ? "off" : "on"}, whatever the system asks for.
        {/if}
      </p>
    </div>
  </div>
  <div class="setting">
    <div class="setting-text" id="a11y-field">Background pattern
      <small>The fine hatching behind the page, which shifts under the pointer. Hidden leaves a plain background.</small>
    </div>
    <div class="setting-control">
      {@render choice("background_field", "a11y-field", [
        { value: "on", label: "Shown" },
        { value: "off", label: "Hidden" },
      ])}
      {#if preferences.background_field === "on" && moreContrast}
        <p class="setting-note">More contrast is on, which hides the pattern.</p>
      {:else if preferences.background_field === "on" && movementOff}
        <p class="setting-note">With movement off the pattern stays still.</p>
      {/if}
    </div>
  </div>
</section>

<section class="settings-group">
  <h2>Seeing</h2>
  <div class="setting">
    <div class="setting-text" id="a11y-contrast">Contrast
      <small>More contrast strengthens text and lines, and hides the background pattern.</small>
    </div>
    <div class="setting-control">
      {@render choice("contrast", "a11y-contrast", [
        { value: "system", label: "Match the system" },
        { value: "standard", label: "Standard" },
        { value: "more", label: "More" },
      ])}
      {#if preferences.contrast === "system"}
        <p class="setting-note" role="status">Your system {systemWantsContrast ? "asks for more contrast." : "does not ask for more contrast."}</p>
      {/if}
    </div>
  </div>
  <div class="setting">
    <div class="setting-text" id="a11y-links">Links
      <small>Always underlined marks a link by more than its colour.</small>
    </div>
    <div class="setting-control">
      {@render choice("link_underlines", "a11y-links", [
        { value: "on-hover", label: "Underlined under the pointer" },
        { value: "always", label: "Always underlined" },
      ])}
    </div>
  </div>
</section>

<section class="settings-group">
  <h2>Reading</h2>
  <div class="setting">
    <div class="setting-text" id="a11y-text-size">Text size
      <small>Scales everything with the text. Your browser's own zoom still works on top of this.</small>
    </div>
    <div class="setting-control">
      {@render choice("text_size", "a11y-text-size", [
        { value: "smaller", label: "Smaller" },
        { value: "standard", label: "Standard" },
        { value: "larger", label: "Larger" },
        { value: "largest", label: "Largest" },
      ])}
    </div>
  </div>
  <div class="setting">
    <div class="setting-text" id="a11y-text-spacing">Text spacing
      <small>Wider adds room between lines, words and letters.</small>
    </div>
    <div class="setting-control">
      {@render choice("text_spacing", "a11y-text-spacing", [
        { value: "standard", label: "Standard" },
        { value: "wider", label: "Wider" },
      ])}
    </div>
  </div>
  <div class="setting sample-row">
    <div class="setting-text">Sample<small>How a reply reads with these settings.</small></div>
    <div class="setting-control">
      <p class="sample">The gateway keeps every session on this machine. <a href="/settings/accessibility" onclick={(event) => event.preventDefault()}>A link looks like this</a>, and <code>code looks like this</code>.</p>
    </div>
  </div>
</section>

<section class="settings-group">
  <div class="setting">
    <div class="setting-text">Reset<small>Puts every setting on this page back to how it started.</small></div>
    <div class="setting-control">
      <button type="button" class="btn" disabled={!changed} onclick={reset}>Reset accessibility settings</button>
    </div>
  </div>
</section>

<style>
  .sample {
    max-width: var(--measure);
    font-size: var(--font-reading);
    line-height: 1.65;
  }

  .sample code {
    font-family: var(--font-mono);
    font-size: 0.92em;
  }
</style>
