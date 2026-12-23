<!--
  How Swage looks. Each choice applies here as it is made, and the gateway
  holds it so that every browser the person uses follows, as it follows a
  change an agent they allow makes.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import {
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

  function set<K extends keyof DisplayPreferences>(key: K, value: DisplayPreferences[K]): void {
    save({ [key]: value });
  }

  type Choice<K extends keyof DisplayPreferences> = {
    key: K;
    label: string;
    help: string;
    options: readonly { value: DisplayPreferences[K]; label: string }[];
  };

  const CHOICES: readonly Choice<keyof DisplayPreferences>[] = [
    {
      key: "theme",
      label: "Theme",
      help: "Match the system follows your device's light or dark setting.",
      options: [
        { value: "system", label: "Match the system" },
        { value: "dark", label: "Dark" },
        { value: "light", label: "Light" },
      ],
    },
    {
      key: "density",
      label: "Spacing",
      help: "Compact fits more of a conversation on the screen.",
      options: [
        { value: "comfortable", label: "Comfortable" },
        { value: "compact", label: "Compact" },
      ],
    },
    {
      key: "conversation_rendering",
      label: "Replies",
      help: "Formatted draws headings, lists, tables and code. Plain text shows a reply exactly as it was written.",
      options: [
        { value: "markdown", label: "Formatted" },
        { value: "plain", label: "Plain text" },
      ],
    },
    {
      key: "message_model_display",
      label: "Model name on messages",
      help: "Shows which model wrote a reply, or which model each of your messages was sent to as well.",
      options: [
        { value: "off", label: "Hidden" },
        { value: "assistant", label: "On replies" },
        { value: "all", label: "On every message" },
      ],
    },
  ];
</script>

{#if failure}<p class="setting-error" role="alert">{failure}</p>{/if}

<section class="settings-group" aria-label="Appearance">
  {#each CHOICES as choice (choice.key)}
    <div class="setting">
      <div class="setting-text" id={`appearance-${choice.key}`}>{choice.label}<small>{choice.help}</small></div>
      <div class="setting-control">
        <div class="segmented" role="group" aria-labelledby={`appearance-${choice.key}`}>
          {#each choice.options as option (option.value)}
            <button
              type="button"
              aria-pressed={preferences[choice.key] === option.value}
              onclick={() => set(choice.key, option.value)}
            >{option.label}</button>
          {/each}
        </div>
      </div>
    </div>
  {/each}
</section>
