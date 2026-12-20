- `just test`, `just verify` and CI no longer run the browser journeys,
  which `just test-e2e` runs on their own: it starts the gateway it built
  wherever Cargo puts its target directory, installs the headless Chromium
  the journeys need when the machine lacks it, and passes its arguments to
  Playwright, so `just test-e2e -g "<journey title>"` runs one journey.
