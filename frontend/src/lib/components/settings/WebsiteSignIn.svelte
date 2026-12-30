<!--
  The way to sign in to a website in the gateway's browser yourself, for one
  that asks for more than a password.
-->
<script lang="ts">
  import { newBrowserPagePath } from "../../browser-page";

  let { onNavigate }: { onNavigate?: (path: string) => void } = $props();

  const path = newBrowserPagePath();

  function follow(event: MouseEvent): void {
    if (!onNavigate || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey || event.button !== 0) return;
    event.preventDefault();
    onNavigate(path);
  }
</script>

<section class="settings-group" aria-label="Manual website sign-in">
  <div class="settings-group-head"><h2>Manual website sign-in</h2></div>
  <p class="settings-group-lead">
    For websites that need interactive sign-in (such as passkeys or phone prompts),
    sign in yourself in the agents' browser. The session stays signed in for them.
  </p>
  <a class="btn" href={path} onclick={follow}>Open a website</a>
</section>
