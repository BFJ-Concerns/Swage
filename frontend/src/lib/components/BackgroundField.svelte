<!--
  The page's background: hatching the pointer presses and drags, drawn behind
  everything else. It is decoration, hidden from assistive technology, and it
  takes no pointer events. Where WebGL 2 is unavailable the page has a plain
  ground.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import { mountHatchingField } from "../motion/hatching-field";

  let canvas: HTMLCanvasElement | undefined = $state();

  onMount(() => (canvas ? mountHatchingField(canvas) ?? undefined : undefined));
</script>

<canvas bind:this={canvas} class="background-field" aria-hidden="true"></canvas>

<style>
  .background-field {
    position: fixed;
    inset: 0;
    width: 100%;
    height: 100%;
    z-index: 0;
    pointer-events: none;
  }
</style>
