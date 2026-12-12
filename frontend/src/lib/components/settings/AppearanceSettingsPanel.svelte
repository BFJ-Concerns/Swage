<!--
  How Swage looks in this browser. Each choice applies as it is made and is
  kept by the browser, not the gateway, so another browser keeps its own.
-->
<script lang="ts">
  import {
    readDisplayPreferences,
    writeDisplayPreferences,
    type DisplayPreferences,
  } from "../../display-preferences";

  let preferences = $state<DisplayPreferences>(readDisplayPreferences());

  function set<K extends keyof DisplayPreferences>(key: K, value: DisplayPreferences[K]): void {
    preferences = { ...preferences, [key]: value };
    writeDisplayPreferences(preferences);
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
