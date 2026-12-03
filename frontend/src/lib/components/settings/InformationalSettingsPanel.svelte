<script lang="ts">
  type InformationalTab = "devices" | "account";

  interface Props {
    tab: InformationalTab;
  }

  let { tab }: Props = $props();

  const CONTENT: Record<InformationalTab, { title: string; body: string }> = {
    devices: {
      title: "Attached devices",
      body: "Devices register and pair through the API, as the documentation describes. They are not listed here yet.",
    },
    account: {
      title: "Account",
      body: "Swage runs for a single operator on their own machine, so there is no account to manage.",
    },
  };

  const content = $derived(CONTENT[tab]);
</script>

<section class="shell-section">
  <h2 class="shell-section-title">{content.title}</h2>
  <p class="shell-empty">{content.body}</p>
</section>
