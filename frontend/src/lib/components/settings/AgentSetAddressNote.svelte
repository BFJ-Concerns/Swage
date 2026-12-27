<script lang="ts">
  // Shown under a service address an agent set: what that means for the
  // calls made to it, and the person's way to take the address as their own.
  interface Props { ontrust: () => Promise<void>; }
  let { ontrust }: Props = $props();
  let trusting = $state(false);
  let failure = $state<string | null>(null);

  async function trust(): Promise<void> {
    trusting = true;
    failure = null;
    try {
      await ontrust();
    } catch (error) {
      failure = error instanceof Error ? error.message : "Could not trust this address.";
    } finally {
      trusting = false;
    }
  }
</script>

<p class="setting-note" role="status">Set by an agent. Swage calls it only if it resolves to a public address or a host and port you already use, and plugins will not send it your granted secrets. <button type="button" class="text-btn" disabled={trusting} onclick={() => void trust()}>Trust this address</button></p>
{#if failure}<p class="setting-error" role="alert">{failure}</p>{/if}
