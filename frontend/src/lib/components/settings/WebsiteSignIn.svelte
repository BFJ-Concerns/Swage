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

<section class="settings-group" aria-label="Signing in yourself">
  <div class="settings-group-head"><h2>Signing in yourself</h2></div>
  <p class="settings-group-lead">
    Some websites want more than a password, such as a code sent to your phone.
    Sign in to one of those yourself in the browser your agents use, and it
    stays signed in for them.
  </p>
  <a class="btn" href={path} onclick={follow}>Open a website</a>
</section>
