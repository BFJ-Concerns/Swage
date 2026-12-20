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
      failure = error instanceof Error ? error.message : "The address could not be trusted.";
    } finally {
      trusting = false;
    }
  }
</script>

<p class="setting-note" role="status">An agent set this address, so Swage calls it only where it leads to a public address or to a host and port you already use, and no plugin sends it a secret you granted. <button type="button" class="text-btn" disabled={trusting} onclick={() => void trust()}>Trust this address</button></p>
{#if failure}<p class="setting-error" role="alert">{failure}</p>{/if}
