<!--
  A folder on the machine the gateway runs on, typed as a path or found by
  browsing. The gateway lists the folders, so the browser and the desktop
  shell choose alike, whichever machine they are on.
-->
<script lang="ts">
  import { tick } from "svelte";
  import { listDirectories } from "../protocol/client";
  import type { DirectoryListing } from "../protocol/DirectoryListing";

  let { id, value = $bindable(""), startAt, label, disabled = false, placeholder }: {
    id: string; value?: string; label?: string; disabled?: boolean; placeholder?: string;
    /** Where browsing opens while no path is typed; the gateway's home folder where left out. */
    startAt?: string;
  } = $props();
  let chooser: HTMLDialogElement;
  let folders = $state<HTMLDivElement>();
  let listing = $state<DirectoryListing | null>(null);
  let loading = $state(false);
  let error = $state("");
  let showHidden = $state(false);
  let generation = 0;

  const hiddenCount = $derived(listing?.directories.filter(isHidden).length ?? 0);
  const shown = $derived(listing?.directories.filter((name) => showHidden || !isHidden(name)) ?? []);
  const status = $derived.by(() => {
    if (loading) return "Loading folders…";
    if (showHidden || hiddenCount === 0) return "";
    return hiddenCount === 1 ? "1 hidden folder is not shown." : `${hiddenCount} hidden folders are not shown.`;
  });

  function isHidden(name: string): boolean {
    return name.startsWith(".");
  }

  function childPath(parent: string, name: string): string {
    return parent.endsWith("/") ? parent + name : `${parent}/${name}`;
  }

  /** Lists `path` and gives the listing, or null where it failed or a later request replaced it. */
  async function browse(path?: string, nearest = false): Promise<DirectoryListing | null> {
    const request = ++generation;
    loading = true;
    error = "";
    try {
      const next = await listDirectories(path, nearest || undefined);
      if (request !== generation) return null;
      listing = next;
      if (folders) folders.scrollTop = 0;
      return next;
    } catch (cause) {
      // The folder already listed stays, to go on from.
      if (request === generation) error = cause instanceof Error ? cause.message : "Could not open this folder.";
      return null;
    } finally {
      if (request === generation) loading = false;
    }
  }

  async function open(): Promise<void> {
    listing = null;
    chooser.showModal();
    // A folder's name may begin or end in a space, so a path is asked for as it stands.
    const wanted = value.trim() ? value : startAt;
    const opened = await browse(wanted, Boolean(wanted));
    if (wanted && opened && opened.path !== wanted) {
      error = `Could not open ${wanted}. Showing ${opened.path} instead.`;
    }
  }

  // Going into a folder removes the button that was pressed, and reaching the
  // top disables "Up one folder"; the keyboard goes on from the new list.
  async function enter(path: string): Promise<void> {
    if (await browse(path)) await focusFolders();
  }

  async function goUp(): Promise<void> {
    if (!listing?.parent) return;
    const opened = await browse(listing.parent);
    if (opened && !opened.parent) await focusFolders();
  }

  async function focusFolders(): Promise<void> {
    await tick();
    folders?.focus();
  }

  function choose(): void {
    if (listing) value = listing.path;
    chooser.close();
  }
</script>

<div class="directory-field">
  <button class="btn small" type="button" aria-label={label && `Browse folders… ${label}`} onclick={() => void open()} {disabled}>Browse folders…</button>
  <input {id} class="input mono" bind:value aria-label={label} {placeholder} {disabled} autocomplete="off" spellcheck="false" />
</div>
<dialog bind:this={chooser} class="float" aria-label="Choose a folder">
  <h2>Choose a folder</h2>
  <p class="location" aria-live="polite">{listing?.path ?? "Folders on the gateway’s machine"}</p>
  <div class="actions">
    <button class="btn small" type="button" onclick={() => void browse()}>Home</button>
    <button class="btn small" type="button" disabled={!listing?.parent} onclick={() => void goUp()}>Up one folder</button>
    <button class="btn small" type="button" aria-pressed={showHidden} onclick={() => (showHidden = !showHidden)}>Show hidden folders</button>
  </div>
  {#if error}<p class="notice error" role="alert"><span>{error}</span></p>{/if}
  {#if listing}
    <div class="folders" role="group" aria-label={`Folders in ${listing.path}`} aria-busy={loading} tabindex="-1" bind:this={folders}>
      {#each shown as name (name)}
        <button class="btn folder" type="button" onclick={() => listing && void enter(childPath(listing.path, name))}>{name}</button>
      {:else}
        <p>{hiddenCount > 0 ? "Every subfolder here is hidden." : "No subfolders."}</p>
      {/each}
    </div>
  {/if}
  <p class="status" role="status">{status}</p>
  <div class="actions closing">
    <button type="button" class="btn" onclick={() => chooser.close()}>Cancel</button>
    <button type="button" class="btn primary" disabled={!listing || loading} onclick={choose}>Choose this folder</button>
  </div>
</dialog>

<style>
  .directory-field, .actions { display: flex; gap: var(--space-2); align-items: center; flex-wrap: wrap; }
  .directory-field { flex: 1 1 18rem; }
  .directory-field input { flex: 1; min-width: 12ch; }
  dialog { margin: auto; max-width: min(36rem, 90vw); width: 100%; padding: var(--space-4); color: var(--ink); }
  .location { margin-block: var(--space-2); font-family: var(--font-mono); font-size: var(--font-label-md); overflow-wrap: anywhere; }
  .notice { margin-top: var(--space-2); overflow-wrap: anywhere; }
  .folders { display: grid; align-content: start; gap: var(--space-1); height: 42vh; overflow-y: auto; margin-top: var(--space-2); padding: 2px; }
  .folder { justify-content: flex-start; text-align: left; white-space: normal; overflow-wrap: anywhere; }
  .status { min-height: 1.5em; margin-block: var(--space-2); color: var(--ink-mute); font-size: var(--font-label-md); }
  .closing { justify-content: flex-end; }
  [aria-pressed="true"] { border-color: var(--accent); background: var(--surface-3); }
</style>
