<!--
  One of the interface's line icons. Icons are decoration beside a text label
  or inside a control that carries its own accessible name, so they are always
  hidden from assistive technology.
-->
<script module lang="ts">
  const PATHS = {
    sessions: "M2 2.5h10v7H6l-3 2.5v-2.5H2z",
    activity: "M1.5 7.5h2.5l1.5-4 3 8 1.5-4h2.5",
    schedules: "M7 3.6V7l2.3 1.5M2 7a5 5 0 1010 0A5 5 0 002 7z",
    settings: "M2 4h10M2 10h10M8 2.5h2.5v3H8zM3.5 8.5H6v3H3.5z",
    surfaces: "M4.5 4.5h7v7h-7zM2.5 9.5v-7h7",
    library: "M2.5 2.5h9v9h-9zM5.5 2.5v9",
    plus: "M7 2v10M2 7h10",
    close: "M3 3l8 8M11 3l-8 8",
    search: "M9 9l3 3M2.4 6a3.6 3.6 0 107.2 0 3.6 3.6 0 00-7.2 0z",
    attach: "M11 6.5L6.8 10.7a2.3 2.3 0 01-3.3-3.3L8 2.9a1.6 1.6 0 012.3 2.3L6 9.5",
    folder: "M1.5 3.5h4l1.5 1.5h5.5v6.5h-11z",
    branch: "M4 2v10M4 8c4 0 6-1 6-4M8.5 1.5h3v3h-3z",
    external: "M5 3h6v6M11 3L4 10",
    download: "M7 1.5v7M4 6l3 3 3-3M2 9v3h10V9",
    stop: "M3.5 3.5h7v7h-7z",
    send: "M2 7h9M7.5 3L11.5 7l-4 4",
    back: "M12 7H3M6.5 3L2.5 7l4 4",
    chevron: "M5 3l4 4-4 4",
    "chevron-down": "M3 5l4 4 4-4",
    more: "M3 7h.01M7 7h.01M11 7h.01",
    check: "M2.5 7.5l3 3 6-7",
    alert: "M7 2l5.5 10h-11zM7 6v3M7 10.6v.2",
    edit: "M2.5 11.5l.6-2.8 6.5-6.5 2.2 2.2-6.5 6.5zM8.3 3.5l2.2 2.2",
    retry: "M11.5 7a4.5 4.5 0 11-1.6-3.4M11.5 2v3h-3",
    trash: "M2.5 4h9M5.5 4V2.5h3V4M3.5 4l.6 7.5h5.8L10.5 4",
    archive: "M2 3h10v2.5H2zM3 5.5v6h8v-6M5.5 8h3",
    inspect: "M2.5 2.5h9v9h-9zM5 5.5h4M5 8.5h2.5",
    menu: "M2 3.5h10M2 7h10M2 10.5h10",
    pause: "M4.5 3v8M9.5 3v8",
    play: "M4 2.5v9l7.5-4.5z",
    device: "M2 3h10v6.5H2zM5 12h4M7 9.5V12",
    link: "M6 8a2.5 2.5 0 003.5 0l2-2a2.5 2.5 0 00-3.5-3.5l-.7.7M8 6a2.5 2.5 0 00-3.5 0l-2 2A2.5 2.5 0 006 11.5l.7-.7",
  } as const;

  export type IconName = keyof typeof PATHS;
</script>

<script lang="ts">
  interface Props {
    name: IconName;
    /** The icon's width and height, in rem. */
    size?: number;
  }

  let { name, size = 0.9375 }: Props = $props();
</script>

<svg
  class="icon"
  viewBox="0 0 14 14"
  width="{size}rem"
  height="{size}rem"
  fill="none"
  stroke="currentColor"
  stroke-width="1.4"
  stroke-linecap="square"
  stroke-linejoin="miter"
  aria-hidden="true"
  focusable="false"
><path d={PATHS[name]} /></svg>

<style>
  .icon { flex: none; display: block; }
</style>
