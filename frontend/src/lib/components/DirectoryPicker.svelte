<script lang="ts">
  import { listDirectories } from "../protocol/client";
  import type { DirectoryListing } from "../protocol/DirectoryListing";

  let { id, value = $bindable(""), label, disabled = false, placeholder }: {
    id: string; value?: string; label?: string; disabled?: boolean; placeholder?: string;
  } = $props();
  let chooser: HTMLDialogElement;
  let listing = $state<DirectoryListing | null>(null);
  let loading = $state(false);
  let error = $state("");
  let generation = 0;

  async function browse(path?: string) {
    const request = ++generation;
    loading = true;
    error = "";
    try {
      const next = await listDirectories(path);
      if (request === generation) listing = next;
    } catch (cause) {
      if (request === generation) error = cause instanceof Error ? cause.message : "Could not open this folder.";
    } finally {
      if (request === generation) loading = false;
    }
  }

  function open() {
    listing = null;
    chooser.showModal();
    void browse(value || undefined);
  }
</script>

<div class="directory-field">
  <button class="btn small" type="button" onclick={open} {disabled}>Browse folders…</button>
  <input {id} class="input mono" bind:value aria-label={label} {placeholder} {disabled} autocomplete="off" spellcheck="false" />
</div>
<dialog bind:this={chooser} aria-label="Choose a folder">
  <h2>Choose a folder</h2>
  <p class="location">{listing?.path ?? "Gateway folders"}</p>
  <div class="actions">
    <button class="btn small" type="button" onclick={() => void browse()}>Home</button>
    <button class="btn small" type="button" disabled={!listing?.parent || loading} onclick={() => listing?.parent && void browse(listing.parent)}>Up one folder</button>
  </div>
  {#if error}<p role="alert">{error}</p>{/if}
  {#if loading}
    <p role="status">Loading folders…</p>
  {:else if listing}
    <div class="folders">
      {#each listing.directories as name (name)}
        <button class="btn folder" type="button" onclick={() => void browse(listing!.path.replace(/[/\\]$/, "") + "/" + name)}>{name}</button>
      {:else}
        <p>No subfolders.</p>
      {/each}
    </div>
  {/if}
  <div class="actions">
    <button type="button" class="btn" onclick={() => chooser.close()}>Cancel</button>
    <button type="button" class="btn primary" disabled={!listing || loading || Boolean(error)} onclick={() => {
      if (listing) value = listing.path;
      chooser.close();
    }}>Choose this folder</button>
  </div>
</dialog>

<style>
  .directory-field, .actions { display: flex; gap: var(--space-2); align-items: center; flex-wrap: wrap; }
  .directory-field input { flex: 1; min-width: 12ch; }
  dialog { max-width: min(36rem, 90vw); width: 100%; color: var(--ink); background: var(--surface); }
  .location, .folder { overflow-wrap: anywhere; }
  .folders { display: grid; max-height: 42vh; overflow-y: auto; margin-block: var(--space-2); }
  .folder { justify-content: flex-start; text-align: left; }
  .actions { justify-content: flex-end; }
</style>
