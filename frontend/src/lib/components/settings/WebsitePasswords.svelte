<!--
  The secrets kept for one website each, which the browser tool types there
  and nowhere else: storing a password for a site, giving one a new value,
  and stopping or resuming its use. No value is ever shown. Each names the
  reference an agent uses it by, since an agent without the `secret` tool
  has no other way to learn it.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import * as generated from "../../protocol/client";
  import type { SecretResponse } from "../../protocol/SecretResponse";
  import { websiteOf } from "../../website-address";

  let kept = $state<SecretResponse[] | null>(null);
  let address = $state("");
  let name = $state("");
  let password = $state("");
  let replacing = $state<string | null>(null);
  let replacement = $state("");
  let busy = $state(false);
  let loadError = $state<string | null>(null);
  let error = $state<string | null>(null);
  let notice = $state("");

  const site = $derived(websiteOf(address));

  onMount(load);

  async function load(): Promise<void> {
    loadError = null;
    try {
      kept = (await generated.listSecrets()).secrets.filter((secret) => secret.scope_kind === "site");
    } catch (err) {
      loadError = err instanceof Error ? err.message : "Failed to load the passwords kept for websites.";
    }
  }

  /** Make one change, then show the list as the gateway holds it. */
  async function change(act: () => Promise<unknown>, done: string, failed: string): Promise<boolean> {
    if (busy) return false;
    busy = true;
    error = null;
    notice = "";
    try {
      await act();
      notice = done;
      await load();
      return true;
    } catch (err) {
      error = err instanceof Error ? err.message : failed;
      return false;
    } finally {
      busy = false;
    }
  }

  async function store(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (!site) {
      error = "Enter the website's address, such as example.org.";
      return;
    }
    const keptFor = site;
    const sent = { address, name, password };
    const stored = await change(
      () => generated.createSecret({
        name: sent.name.trim() || new URL(keptFor).host,
        material_kind: "password",
        owner_kind: "operator",
        backend_kind: "managed",
        scope_kind: "site",
        scope_id: keptFor,
        value: sent.password,
      }),
      `Password stored for ${keptFor}.`,
      "Failed to store the password.",
    );
    if (!stored) return;
    // What was typed while it was being stored is the next one's, and stays.
    if (address === sent.address) address = "";
    if (name === sent.name) name = "";
    if (password === sent.password) password = "";
  }

  async function replace(event: SubmitEvent, secret: SecretResponse): Promise<void> {
    event.preventDefault();
    const sent = replacement;
    const replaced = await change(
      () => generated.rotateSecret(secret.id, { value: sent }),
      `${secret.name} has its new value.`,
      "Failed to replace the value.",
    );
    // A further value typed while that one was being saved is not saved yet.
    if (replaced && replacement === sent) stopReplacing();
  }

  function stopReplacing(): void {
    replacing = null;
    replacement = "";
  }

  function startReplacing(id: string): void {
    replacing = id;
    replacement = "";
  }
</script>

<section class="settings-group" aria-label="Website passwords">
  <div class="settings-group-head"><h2>Website passwords</h2></div>
  <p class="settings-group-lead">
    A password kept for one website, which an agent can have the browser type
    there and on no other site. The agent never sees it. To have an agent sign
    in with one, give it the password's reference.
  </p>
  {#if loadError}
    <p class="notice error" role="alert"><span>{loadError}</span> <button type="button" class="btn small" onclick={load}>Try again</button></p>
  {/if}
  {#if kept}
    <ul class="ruled-list">
      {#each kept as secret (secret.id)}
        {@const active = secret.status === "active"}
        <li>
          <div class="kept">
            <span class="what">{secret.name} — {secret.scope_id}{active ? "" : " (revoked: typed nowhere)"}</span>
            {#if secret.owner_kind === "agent"}<small>Stored by an agent</small>{/if}
            <code>{secret.reference}</code>
          </div>
          <div class="actions">
            {#if active && secret.backend_kind === "managed" && replacing !== secret.id}
              <button type="button" class="btn small" aria-label={`Replace the value of ${secret.name}`} disabled={busy} onclick={() => startReplacing(secret.id)}>Replace</button>
            {/if}
            {#if active}
              <button
                type="button" class="btn small" aria-label={`Revoke ${secret.name}`} disabled={busy}
                onclick={() => change(() => generated.revokeSecret(secret.id), `${secret.name} is revoked.`, "Failed to revoke the password.")}
              >Revoke</button>
            {:else}
              <button
                type="button" class="btn small" aria-label={`Restore ${secret.name}`} disabled={busy}
                onclick={() => change(() => generated.restoreSecret(secret.id), `${secret.name} can be used again.`, "Failed to restore the password.")}
              >Restore</button>
            {/if}
          </div>
          {#if active && replacing === secret.id}
            <form class="replace" onsubmit={(event) => replace(event, secret)}>
              <input class="input" type="password" autocomplete="new-password" aria-label={`New value for ${secret.name}`} bind:value={replacement} />
              <button type="submit" class="btn small primary" disabled={busy || !replacement}>Save</button>
              <button type="button" class="btn small" disabled={busy} onclick={stopReplacing}>Cancel</button>
            </form>
          {/if}
        </li>
      {:else}
        <li class="none">No password is kept for a website.</li>
      {/each}
    </ul>
  {:else if !loadError}<p class="settings-empty" role="status">Loading…</p>{/if}

  <form onsubmit={store}>
    <div class="setting">
      <label class="setting-text" for="website-password-site">Website<small>The address of the page you sign in on.</small></label>
      <div class="setting-control">
        <input id="website-password-site" class="input" type="text" inputmode="url" autocomplete="off" autocapitalize="none" spellcheck="false" placeholder="example.org" bind:value={address} />
        {#if site}<p class="setting-note">Typed on {site} only.</p>{/if}
      </div>
    </div>
    <div class="setting">
      <label class="setting-text" for="website-password-name">Name<small>What to call it. Left empty, the website's own name.</small></label>
      <div class="setting-control">
        <input id="website-password-name" class="input" type="text" autocomplete="off" bind:value={name} />
      </div>
    </div>
    <div class="setting">
      <label class="setting-text" for="website-password-value">Password</label>
      <div class="setting-control">
        <input id="website-password-value" class="input" type="password" autocomplete="new-password" bind:value={password} />
      </div>
    </div>
    <button type="submit" class="btn primary" disabled={busy || !address.trim() || !password}>Store password</button>
  </form>
  {#if error}<p class="notice error" role="alert"><span>{error}</span></p>{/if}
  {#if notice}<p class="notice success" role="status"><span>{notice}</span></p>{/if}
</section>

<style>
  li {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-2) var(--space-4);
    padding: 0.5rem 0;
    font-size: var(--font-body-sm);
  }

  .kept {
    display: grid;
    gap: var(--space-1);
    min-width: 0;
  }

  .kept small,
  .none {
    color: var(--ink-mute);
  }

  code {
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
    overflow-wrap: anywhere;
  }

  .actions,
  .replace {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }

  .replace {
    flex-basis: 100%;
  }

  ul + form {
    margin-top: var(--space-4);
  }
</style>
