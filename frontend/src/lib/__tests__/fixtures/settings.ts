import type { SettingsResponse } from "../../types";

export function emptySettings(): SettingsResponse {
  return {
    revision: { gateway_run: "9f1c7c0e-52a4-4d0c-8f0e-3a5b1d2c4e6f", number: 0 },
    providers: {},
    default_provider: "",
    models: {},
    model_effort_choices: {},
    default_model: "",
    default_model_automatic: false,
    listed_model_counts: {},
    generation_presets: {},
    tools: {
      max_identical_failures: 3,
      shell_timeout_secs: 30,
      python_execute: {
        enabled: true,
        timeout_secs: 30,
        startup_timeout_secs: 10,
        idle_ttl_secs: 60,
        warm_target: 1,
        max_workers: 1,
        runtime_policy: "bundled_then_system",
        runtime_path: null,
      },
      max_output_bytes: 100_000,
      search: null,
      browser: {
        binary_path: null,
        page_idle_secs: 300,
        process_idle_secs: 600,
        max_snapshot_bytes: 40_000,
        screenshots: "actions",
        allow_hosts: [],
      },
      allow: ["*"],
      deny: [],
      bundles: {},
      require_approval: ["shell", "file_edit", "file_write", "python_execute"],
    },
    hitl: {
      timeout: 300,
      timeout_policy: "reject",
    },
    sandbox: {
      enabled: true,
      allow_degraded_execution: false,
      network: "open",
      egress_hosts: [],
      environment_passthrough: [],
      local_sockets: [],
    },
    context: {
      assembly: "default",
      diagnose_failures: true,
      alternatives: [],
      timeout: 5,
      budget: null,
    },
    pricing: {
      models: {},
    },
    observability: {
      force_on: false,
    },
    communication: {
      context_transfer: {
        mode: "none",
        allowed_fields: [],
        summary_budget: null,
        targets: {},
      },
      message_ttl_secs: 86_400,
      expiry_interval_secs: 60,
    },
    display: {},
    sessions: { archive_after_days: 7, max_delegation_depth: 4 },
    memory: { curator: true, curator_idle_minutes: 10 },
    attachments: { accepted_schemes: ["https", "data"] },
    connections: { old_servers: [] },
    logins: { save_command: "", read_command: "", remove_command: "" },
    voice: {},
    restart_required: false,
    can_restart: false,
  };
}

