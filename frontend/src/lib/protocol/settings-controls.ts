// Generated from the runtime settings schema.
export const settingsControls = [
  {
    "fields": {
      "accepted_schemes": {
        "default": [
          "https",
          "data"
        ],
        "description": "The URI schemes an image reference may arrive under, each without its colon. Defaults: https and data. Saved changes apply to new turns; provider restrictions still apply.",
        "items": {
          "pattern": "^[A-Za-z][A-Za-z0-9+.-]*$",
          "type": "string"
        },
        "minItems": 1,
        "title": "Image reference schemes",
        "type": "array",
        "x-input-label": "Accepted image reference schemes",
        "x-item-rule": "a letter followed by letters, digits, +, - or . (without a colon)",
        "x-settings-levels": [
          "Global",
          "Topic",
          "Agent"
        ],
        "x-settings-offers": "image_reference_scheme"
      }
    },
    "panel": "automation",
    "saveRoute": "general",
    "section": "attachments"
  },
  {
    "fields": null,
    "panel": "none",
    "saveRoute": "general",
    "section": "busy_send"
  },
  {
    "fields": {
      "context_transfer": {
        "additionalProperties": false,
        "default": {
          "allowed_fields": [],
          "mode": "none",
          "summary_budget": null,
          "targets": {}
        },
        "description": "Context transfer policy, with overrides for particular targets.",
        "properties": {
          "allowed_fields": {
            "description": "For explicit transfer: which kinds of message are forwarded.",
            "items": {
              "enum": [
                "system",
                "user",
                "assistant"
              ],
              "type": "string"
            },
            "type": "array"
          },
          "mode": {
            "description": "How much of the sender's context is forwarded: none, the message kinds in `allowed_fields`, or a summary.",
            "enum": [
              "none",
              "explicit",
              "summary"
            ],
            "type": "string"
          },
          "summary_budget": {
            "description": "For summary transfer: the length the summary is asked to keep to,\nin tokens. The summariser is told it as a word count; nothing cuts\na summary that runs over.",
            "format": "uint32",
            "minimum": 0,
            "type": [
              "integer",
              "null"
            ]
          },
          "targets": {
            "additionalProperties": {
              "additionalProperties": false,
              "description": "The context transfer policy for one target agent. A field left out\nis taken from the policy for every target.",
              "properties": {
                "allowed_fields": {
                  "description": "For explicit transfer: which kinds of message reach this target.",
                  "items": {
                    "enum": [
                      "system",
                      "user",
                      "assistant"
                    ],
                    "type": "string"
                  },
                  "type": [
                    "array",
                    "null"
                  ]
                },
                "mode": {
                  "description": "How much of the sender's context reaches this target.",
                  "enum": [
                    "none",
                    "explicit",
                    "summary",
                    null
                  ],
                  "type": [
                    "string",
                    "null"
                  ]
                },
                "summary_budget": {
                  "description": "For summary transfer: the length the summary is asked to keep to, in tokens.",
                  "format": "uint32",
                  "minimum": 0,
                  "type": [
                    "integer",
                    "null"
                  ]
                }
              },
              "type": "object"
            },
            "description": "Policies for particular target agents, by agent id.",
            "type": "object"
          }
        },
        "required": [
          "mode",
          "allowed_fields",
          "targets"
        ],
        "title": "Context transfer",
        "type": "object",
        "x-settings-levels": [
          "Global",
          "Topic",
          "Agent"
        ]
      },
      "expiry_interval_secs": {
        "default": 60,
        "description": "Seconds between checks for expired messages.",
        "format": "uint64",
        "minimum": 1,
        "title": "Message expiry check interval",
        "type": "integer",
        "x-settings-levels": [
          "Global"
        ]
      },
      "message_ttl_secs": {
        "default": 86400,
        "description": "Seconds a pending message survives before it expires.",
        "format": "uint64",
        "minimum": 1,
        "title": "Message lifetime",
        "type": "integer",
        "x-settings-levels": [
          "Global",
          "Topic",
          "Agent"
        ]
      }
    },
    "panel": "none",
    "saveRoute": "general",
    "section": "communication"
  },
  {
    "fields": {
      "old_servers": {
        "default": [],
        "description": "Servers to connect to even though their encryption is too old for any current operating system, one per line, such as printer.example or printer.example:8443. Most old servers, including those with only TLS 1.0 or 1.1, need no line here: add one when an error says that Swage refused it as too old. Someone on the network between could read or change what is sent to a server named here, passwords and keys included. A server's certificate is still checked. Remove a line to stop connecting to that server.",
        "items": {
          "pattern": "^(https://)?([A-Za-z0-9._-]+|\\[[0-9A-Fa-f:.]+\\])(:[0-9]{1,5})?/?$",
          "type": "string"
        },
        "title": "Old servers",
        "type": "array",
        "x-input-label": "Old servers",
        "x-item-rule": "a server's name or address, with a colon and its port where that is not 443",
        "x-settings-levels": [
          "Global"
        ]
      }
    },
    "panel": "automation",
    "saveRoute": "general",
    "section": "connections"
  },
  {
    "fields": {
      "alternatives": {
        "default": [],
        "description": "Named context assemblies registered as hidden alternatives to the\nconfigured default. Selection records the chosen name locally.",
        "items": {
          "type": "string"
        },
        "type": "array"
      },
      "assembly": {
        "default": "default",
        "description": "Name of the assembly that builds each turn's context; default is the built-in one.",
        "minLength": 1,
        "title": "Context assembly",
        "type": "string",
        "x-input-label": "Context assembly",
        "x-settings-levels": [
          "Global",
          "Topic",
          "Agent"
        ],
        "x-settings-offers": "context_assembly"
      },
      "budget": {
        "default": null,
        "description": "Most tokens a turn's context may hold. Leave empty to use the model's limit.",
        "format": "uint",
        "minimum": 1,
        "title": "Context token budget",
        "type": [
          "integer",
          "null"
        ],
        "x-input-label": "Context token budget",
        "x-settings-levels": [
          "Global",
          "Topic",
          "Agent"
        ]
      },
      "compaction_threshold": {
        "anyOf": [
          {
            "description": "The size past which a turn's context is compacted, counted in messages or\nin tokens.",
            "oneOf": [
              {
                "additionalProperties": false,
                "properties": {
                  "messages": {
                    "format": "uint32",
                    "minimum": 0,
                    "type": "integer"
                  }
                },
                "required": [
                  "messages"
                ],
                "type": "object"
              },
              {
                "additionalProperties": false,
                "properties": {
                  "tokens": {
                    "format": "uint64",
                    "minimum": 0,
                    "type": "integer"
                  }
                },
                "required": [
                  "tokens"
                ],
                "type": "object"
              }
            ]
          },
          {
            "type": "null"
          }
        ],
        "description": "Compact after a chosen number of messages or tokens. Unset,\nuse 80% of the model's input capacity after allowing for a reply.\nAn unknown context window is taken to be 32,768 tokens."
      },
      "diagnose_failures": {
        "default": true,
        "description": "When calls or turns keep failing, replace older messages with notes and a diagnosis. Switch off to keep the usual conversation history and size limits.",
        "title": "Repeated failures",
        "type": "boolean",
        "x-input-label": "Diagnose repeated failures",
        "x-settings-levels": [
          "Global",
          "Topic",
          "Agent"
        ]
      },
      "diagnosis_reader_model": {
        "description": "The model entry (a catalogue name or alias) that reads the history\nfor where things went wrong when a session keeps hitting walls.\nUnset, the session's own model reads it.",
        "type": [
          "string",
          "null"
        ]
      },
      "diagnosis_synthesis_model": {
        "description": "The model entry (a catalogue name or alias) that writes the diagnosis\na stalled session continues from, out of the readers' reports. Unset,\nthe session's own model writes it.",
        "type": [
          "string",
          "null"
        ]
      },
      "timeout": {
        "default": 5,
        "description": "Seconds context assembly may take before the turn stops waiting.",
        "format": "uint64",
        "minimum": 1,
        "title": "Context assembly timeout",
        "type": "integer",
        "x-settings-levels": [
          "Global",
          "Topic",
          "Agent"
        ],
        "x-unit": "seconds"
      }
    },
    "panel": "automation",
    "saveRoute": "general",
    "section": "context"
  },
  {
    "fields": {
      "background_field": {
        "description": "Whether the page's background pattern is drawn.",
        "enum": [
          "on",
          "off",
          null
        ],
        "type": [
          "string",
          "null"
        ]
      },
      "contrast": {
        "description": "The device's contrast setting, standard contrast, or more.",
        "enum": [
          "system",
          "standard",
          "more",
          null
        ],
        "type": [
          "string",
          "null"
        ]
      },
      "conversation_rendering": {
        "description": "Whether replies are drawn from their Markdown or shown as plain text.",
        "enum": [
          "markdown",
          "plain",
          null
        ],
        "type": [
          "string",
          "null"
        ]
      },
      "density": {
        "description": "How much space surrounds the page's contents.",
        "enum": [
          "compact",
          "comfortable",
          null
        ],
        "type": [
          "string",
          "null"
        ]
      },
      "link_underlines": {
        "description": "Whether links are underlined always or only under the pointer.",
        "enum": [
          "on-hover",
          "always",
          null
        ],
        "type": [
          "string",
          "null"
        ]
      },
      "message_model_display": {
        "description": "Which messages name the model that wrote them.",
        "enum": [
          "off",
          "assistant",
          "all",
          null
        ],
        "type": [
          "string",
          "null"
        ]
      },
      "motion": {
        "description": "Whether things on the page move.",
        "enum": [
          "system",
          "on",
          "off",
          null
        ],
        "type": [
          "string",
          "null"
        ]
      },
      "text_size": {
        "description": "The size of the page's text.",
        "enum": [
          "smaller",
          "standard",
          "larger",
          "largest",
          null
        ],
        "type": [
          "string",
          "null"
        ]
      },
      "text_spacing": {
        "description": "The space between letters, words and lines.",
        "enum": [
          "standard",
          "wider",
          null
        ],
        "type": [
          "string",
          "null"
        ]
      },
      "theme": {
        "description": "Light, dark, or the device's own setting.",
        "enum": [
          "system",
          "light",
          "dark",
          null
        ],
        "type": [
          "string",
          "null"
        ]
      }
    },
    "panel": "none",
    "saveRoute": "general",
    "section": "display"
  },
  {
    "fields": {
      "location": {
        "additionalProperties": false,
        "description": "The timer for a question about a location outside the granted ones.",
        "properties": {
          "timeout": {
            "default": null,
            "description": "Seconds this kind of question waits before its policy applies.",
            "format": "uint64",
            "minimum": 1,
            "title": "Timeout",
            "type": [
              "integer",
              "null"
            ],
            "x-settings-levels": [
              "Global",
              "Topic",
              "Agent"
            ],
            "x-unit": "seconds"
          },
          "timeout_policy": {
            "default": null,
            "description": "What a timer that runs out does to the turn, for this kind.",
            "enum": [
              "reject",
              "interrupt",
              null
            ],
            "title": "Timeout policy",
            "type": [
              "string",
              "null"
            ],
            "x-settings-levels": [
              "Global",
              "Topic",
              "Agent"
            ]
          }
        },
        "type": [
          "object",
          "null"
        ]
      },
      "question_minutes": {
        "default": null,
        "description": "How long an agent waits for your answer before carrying on without it. Leave blank to wait indefinitely. Approval timers do not apply. Starting an answer pauses this timer.",
        "format": "uint32",
        "minimum": 1,
        "title": "Wait for your answer",
        "type": [
          "integer",
          "null"
        ],
        "x-settings-levels": [
          "Global"
        ],
        "x-unit": "minutes"
      },
      "site": {
        "additionalProperties": false,
        "description": "The timer for a question about an unfamiliar site.",
        "properties": {
          "timeout": {
            "default": null,
            "description": "Seconds this kind of question waits before its policy applies.",
            "format": "uint64",
            "minimum": 1,
            "title": "Timeout",
            "type": [
              "integer",
              "null"
            ],
            "x-settings-levels": [
              "Global",
              "Topic",
              "Agent"
            ],
            "x-unit": "seconds"
          },
          "timeout_policy": {
            "default": null,
            "description": "What a timer that runs out does to the turn, for this kind.",
            "enum": [
              "reject",
              "interrupt",
              null
            ],
            "title": "Timeout policy",
            "type": [
              "string",
              "null"
            ],
            "x-settings-levels": [
              "Global",
              "Topic",
              "Agent"
            ]
          }
        },
        "type": [
          "object",
          "null"
        ]
      },
      "timeout": {
        "default": null,
        "description": "How long a request for permission waits before the timeout policy applies. Leave blank to wait indefinitely unless the request has its own timer.",
        "format": "uint64",
        "minimum": 1,
        "title": "Approval timeout",
        "type": [
          "integer",
          "null"
        ],
        "x-settings-levels": [
          "Global",
          "Topic",
          "Agent"
        ],
        "x-unit": "seconds"
      },
      "timeout_policy": {
        "default": "reject",
        "description": "What a timer that runs out does to the turn: reject the request and continue, or interrupt the turn.",
        "enum": [
          "reject",
          "interrupt"
        ],
        "title": "Timeout policy",
        "type": "string",
        "x-input-label": "Approval timeout policy",
        "x-settings-levels": [
          "Global",
          "Topic",
          "Agent"
        ]
      },
      "tool_call": {
        "additionalProperties": false,
        "description": "The timer for a question about a tool's call.",
        "properties": {
          "timeout": {
            "default": null,
            "description": "Seconds this kind of question waits before its policy applies.",
            "format": "uint64",
            "minimum": 1,
            "title": "Timeout",
            "type": [
              "integer",
              "null"
            ],
            "x-settings-levels": [
              "Global",
              "Topic",
              "Agent"
            ],
            "x-unit": "seconds"
          },
          "timeout_policy": {
            "default": null,
            "description": "What a timer that runs out does to the turn, for this kind.",
            "enum": [
              "reject",
              "interrupt",
              null
            ],
            "title": "Timeout policy",
            "type": [
              "string",
              "null"
            ],
            "x-settings-levels": [
              "Global",
              "Topic",
              "Agent"
            ]
          }
        },
        "type": [
          "object",
          "null"
        ]
      },
      "unrestricted": {
        "additionalProperties": false,
        "description": "The timer for switching to unrestricted.",
        "properties": {
          "timeout": {
            "default": null,
            "description": "Seconds this kind of question waits before its policy applies.",
            "format": "uint64",
            "minimum": 1,
            "title": "Timeout",
            "type": [
              "integer",
              "null"
            ],
            "x-settings-levels": [
              "Global",
              "Topic",
              "Agent"
            ],
            "x-unit": "seconds"
          },
          "timeout_policy": {
            "default": null,
            "description": "What a timer that runs out does to the turn, for this kind.",
            "enum": [
              "reject",
              "interrupt",
              null
            ],
            "title": "Timeout policy",
            "type": [
              "string",
              "null"
            ],
            "x-settings-levels": [
              "Global",
              "Topic",
              "Agent"
            ]
          }
        },
        "type": [
          "object",
          "null"
        ]
      },
      "unsandboxed": {
        "additionalProperties": false,
        "description": "The timer for the question whether to run without the sandbox.",
        "properties": {
          "timeout": {
            "default": null,
            "description": "Seconds this kind of question waits before its policy applies.",
            "format": "uint64",
            "minimum": 1,
            "title": "Timeout",
            "type": [
              "integer",
              "null"
            ],
            "x-settings-levels": [
              "Global",
              "Topic",
              "Agent"
            ],
            "x-unit": "seconds"
          },
          "timeout_policy": {
            "default": null,
            "description": "What a timer that runs out does to the turn, for this kind.",
            "enum": [
              "reject",
              "interrupt",
              null
            ],
            "title": "Timeout policy",
            "type": [
              "string",
              "null"
            ],
            "x-settings-levels": [
              "Global",
              "Topic",
              "Agent"
            ]
          }
        },
        "type": [
          "object",
          "null"
        ]
      }
    },
    "panel": "automation",
    "saveRoute": "general",
    "section": "hitl"
  },
  {
    "fields": {
      "read_command": {
        "default": "",
        "description": "A shell command that prints a login your own password store keeps, from the entry SWAGE_LOGIN_ID identifies. It runs each time the login is used, and before one is saved, to check that nothing would be written over. Where there is no such entry it must succeed and print nothing, unless all three commands use SWAGE_LOGIN_ID, when it may fail as well: a locked store fails too, and Swage cannot tell the two apart.",
        "title": "Command that reads a login",
        "type": "string",
        "x-input-label": "Read a login with",
        "x-settings-host-reach": true,
        "x-settings-levels": [
          "Global"
        ]
      },
      "remove_command": {
        "default": "",
        "description": "A shell command that removes the entry SWAGE_LOGIN_ID identifies from your own password store.",
        "title": "Command that removes a login",
        "type": "string",
        "x-input-label": "Remove a login with",
        "x-settings-host-reach": true,
        "x-settings-levels": [
          "Global"
        ]
      },
      "save_command": {
        "default": "",
        "description": "A shell command that saves a login in your own password store. It runs on the machine Swage runs on, outside the sandbox, and is given the login on its standard input, with SWAGE_LOGIN_ID identifying the entry to save it in and SWAGE_LOGIN_NAME saying what it is called. File it under SWAGE_LOGIN_ID, in all three commands. Replacing a login saves it in a new entry, with a new id, and then removes the old one, so a failed save never costs you the login you had. If your commands file a login under its name instead, Swage cannot replace it there, and saves a new one only where it can tell that nothing would be written over. Leave all three commands empty to have Swage keep logins itself. Logins you have already stored stay where they are.",
        "title": "Command that saves a login",
        "type": "string",
        "x-input-label": "Save a login with",
        "x-settings-host-reach": true,
        "x-settings-levels": [
          "Global"
        ]
      }
    },
    "panel": "automation",
    "saveRoute": "general",
    "section": "logins"
  },
  {
    "fields": {
      "curator": {
        "default": true,
        "description": "Whether the curator reads conversations you are in into your memory once they go quiet. Off stops every pass it would run unasked; an instruction you give it in Settings still runs.",
        "title": "Memory curator",
        "type": "boolean",
        "x-input-label": "Curate memory from idle conversations",
        "x-settings-levels": [
          "Global"
        ]
      },
      "curator_idle_minutes": {
        "default": 10,
        "description": "Minutes a conversation you are in must have been idle before the curator reads what was said into your memory.",
        "format": "uint64",
        "maximum": 10080,
        "minimum": 1,
        "title": "Memory curation",
        "type": "integer",
        "x-input-label": "Curate memory after idle minutes",
        "x-quantity": "Memory curation idle minutes",
        "x-settings-levels": [
          "Global"
        ]
      }
    },
    "panel": "automation",
    "saveRoute": "general",
    "section": "memory"
  },
  {
    "fields": {
      "force_on": {
        "default": false,
        "description": "Every connection receives every observability channel without subscribing.",
        "title": "Observability for every connection",
        "type": "boolean",
        "x-settings-levels": [
          "Global"
        ]
      }
    },
    "panel": "none",
    "saveRoute": "general",
    "section": "observability"
  },
  {
    "fields": {
      "models": {
        "additionalProperties": {
          "additionalProperties": false,
          "description": "What one model's tokens cost.",
          "properties": {
            "cache_read_price_per_mtok": {
              "default": null,
              "description": "Price of a million input tokens the provider read from its prompt cache, in microcents. Left out, input the cache served is priced as any other input.",
              "format": "int64",
              "minimum": 0,
              "title": "Cached input price per million tokens",
              "type": [
                "integer",
                "null"
              ],
              "x-settings-levels": [
                "Global"
              ]
            },
            "cache_write_long_price_per_mtok": {
              "default": null,
              "description": "Price of a million input tokens the provider wrote to its prompt cache for the longer of the two lifetimes it sells, in microcents. Left out, such a write is priced as any other write to the cache.",
              "format": "int64",
              "minimum": 0,
              "title": "Longer cache write price per million tokens",
              "type": [
                "integer",
                "null"
              ],
              "x-settings-levels": [
                "Global"
              ]
            },
            "cache_write_price_per_mtok": {
              "default": null,
              "description": "Price of a million input tokens the provider wrote to its prompt cache, in microcents. Left out, input written to the cache is priced as any other input.",
              "format": "int64",
              "minimum": 0,
              "title": "Cache write price per million tokens",
              "type": [
                "integer",
                "null"
              ],
              "x-settings-levels": [
                "Global"
              ]
            },
            "input_price_per_mtok": {
              "default": 0,
              "description": "Price of a million input tokens, in microcents.",
              "format": "int64",
              "minimum": 0,
              "title": "Input price per million tokens",
              "type": "integer",
              "x-settings-levels": [
                "Global"
              ]
            },
            "output_price_per_mtok": {
              "default": 0,
              "description": "Price of a million output tokens, in microcents.",
              "format": "int64",
              "minimum": 0,
              "title": "Output price per million tokens",
              "type": "integer",
              "x-settings-levels": [
                "Global"
              ]
            }
          },
          "required": [
            "input_price_per_mtok",
            "output_price_per_mtok"
          ],
          "type": "object"
        },
        "default": {},
        "description": "Prices by model name.",
        "title": "Model prices",
        "type": "object",
        "x-settings-levels": [
          "Global"
        ]
      }
    },
    "panel": "none",
    "saveRoute": "general",
    "section": "pricing"
  },
  {
    "fields": {
      "archive_after_days": {
        "default": 7,
        "description": "Days without a user or assistant message before a session leaves the recent list. Only a session with a turn executing stays; the next turn on an archived session brings it back, and nothing is cancelled.",
        "format": "uint64",
        "maximum": 3650,
        "minimum": 1,
        "title": "Session archiving",
        "type": "integer",
        "x-input-label": "Archive sessions after days",
        "x-quantity": "Archive delay",
        "x-settings-levels": [
          "Global"
        ],
        "x-unit": "days"
      },
      "max_delegation_depth": {
        "default": 4,
        "description": "Maximum child levels in a delegation chain, including cycles. Changes apply to new chains.",
        "format": "uint64",
        "minimum": 1,
        "title": "Delegation depth",
        "type": "integer",
        "x-input-label": "Maximum delegation depth",
        "x-settings-levels": [
          "Global",
          "Topic",
          "Agent"
        ]
      }
    },
    "panel": "automation",
    "saveRoute": "general",
    "section": "sessions"
  },
  {
    "fields": {
      "allow": {
        "description": "Tool names, bundle names, or `*` for every tool.",
        "items": {
          "type": "string"
        },
        "type": "array"
      },
      "browser": {
        "additionalProperties": false,
        "description": "The gateway-hosted browser.",
        "properties": {
          "allow_hosts": {
            "description": "Hosts the browser may reach beyond the defaults, private and\nloopback addresses included. Swage's own address is refused\nwhatever is listed here.",
            "items": {
              "type": "string"
            },
            "type": "array",
            "x-settings-host-reach": true
          },
          "binary_path": {
            "description": "The browser executable. Unset, the gateway looks for one.",
            "type": [
              "string",
              "null"
            ],
            "x-settings-host-reach": true
          },
          "max_snapshot_bytes": {
            "description": "Most bytes of a page snapshot returned to the model.",
            "format": "uint",
            "minimum": 0,
            "type": "integer"
          },
          "page_idle_secs": {
            "description": "Seconds an idle page is kept open.",
            "format": "uint64",
            "minimum": 0,
            "type": "integer"
          },
          "process_idle_secs": {
            "description": "Seconds an idle browser process is kept running.",
            "format": "uint64",
            "minimum": 0,
            "type": "integer"
          },
          "screenshots": {
            "description": "Which actions keep a screenshot.",
            "enum": [
              "off",
              "actions",
              "all"
            ],
            "type": "string"
          }
        },
        "required": [
          "page_idle_secs",
          "process_idle_secs",
          "max_snapshot_bytes",
          "screenshots",
          "allow_hosts"
        ],
        "type": "object"
      },
      "bundles": {
        "additionalProperties": {
          "items": {
            "type": "string"
          },
          "type": "array"
        },
        "description": "Bundle name to the tool names it stands for.",
        "type": "object"
      },
      "deny": {
        "description": "Tool names, bundles or patterns withheld even when allowed.",
        "items": {
          "type": "string"
        },
        "type": "array"
      },
      "max_identical_failures": {
        "description": "End the turn after this many failures of the same tool with the same arguments since the last successful tool call. Refusals count in every turn. Calls that ran and failed count only in unattended turns.",
        "format": "uint32",
        "minimum": 0,
        "type": "integer"
      },
      "max_output_bytes": {
        "description": "Bytes of a tool's result kept before the rest is cut.",
        "format": "uint",
        "minimum": 0,
        "type": "integer"
      },
      "python_execute": {
        "additionalProperties": false,
        "description": "Python execution, shared by python-backed features.",
        "properties": {
          "enabled": {
            "description": "Whether Python execution is offered at all.",
            "type": "boolean"
          },
          "idle_ttl_secs": {
            "description": "Seconds an idle worker is kept.",
            "format": "uint64",
            "minimum": 0,
            "type": "integer"
          },
          "max_workers": {
            "description": "Most workers at once. Unset, the machine's parallelism up to eight.",
            "format": "uint",
            "minimum": 0,
            "type": "integer"
          },
          "runtime_path": {
            "description": "An interpreter to use in place of the one the policy finds.",
            "type": [
              "string",
              "null"
            ],
            "x-settings-host-reach": true
          },
          "runtime_policy": {
            "description": "Where the interpreter is found.",
            "enum": [
              "bundled_then_system"
            ],
            "type": "string"
          },
          "startup_timeout_secs": {
            "description": "Seconds a worker may take to start.",
            "format": "uint64",
            "minimum": 0,
            "type": "integer"
          },
          "timeout_secs": {
            "description": "Seconds one execution may run.",
            "format": "uint64",
            "minimum": 0,
            "type": "integer"
          },
          "warm_target": {
            "description": "Workers kept started and waiting.",
            "format": "uint",
            "minimum": 0,
            "type": "integer"
          }
        },
        "required": [
          "enabled",
          "timeout_secs",
          "startup_timeout_secs",
          "idle_ttl_secs",
          "warm_target",
          "max_workers",
          "runtime_policy"
        ],
        "type": "object"
      },
      "recent_result_images": {
        "description": "How many of the most recent images that tool results carry reach\na model that reads images as images; older ones reach it as the\ntext naming where each is saved. Zero sends none. Unset, three.",
        "format": "uint32",
        "minimum": 0,
        "type": [
          "integer",
          "null"
        ]
      },
      "require_approval": {
        "default": [],
        "description": "Tools that ask a person before each call: a tool name, or a table\nwith `tool` and its own `timeout` and `timeout_policy`.",
        "items": {
          "anyOf": [
            {
              "type": "string"
            },
            {
              "additionalProperties": false,
              "properties": {
                "timeout": {
                  "format": "uint64",
                  "minimum": 0,
                  "type": [
                    "integer",
                    "null"
                  ]
                },
                "timeout_policy": {
                  "enum": [
                    "reject",
                    "interrupt",
                    null
                  ],
                  "type": [
                    "string",
                    "null"
                  ]
                },
                "tool": {
                  "type": "string"
                }
              },
              "required": [
                "tool"
              ],
              "type": "object"
            }
          ]
        },
        "type": "array",
        "x-settings-save-route": "scoped_security"
      },
      "search": {
        "additionalProperties": false,
        "description": "The web search backend. Unset, web search is off.",
        "properties": {
          "base_url": {
            "description": "The backend's endpoint, such as http://localhost:8080.",
            "type": "string",
            "x-settings-address": true
          },
          "provider_type": {
            "default": "searxng",
            "description": "Which search backend answers.",
            "enum": [
              "searxng"
            ],
            "title": "Search provider",
            "type": "string",
            "x-settings-levels": [
              "Global",
              "Topic",
              "Agent"
            ]
          }
        },
        "required": [
          "provider_type",
          "base_url"
        ],
        "type": [
          "object",
          "null"
        ]
      },
      "shell_timeout_secs": {
        "default": 300,
        "description": "Seconds a shell command may run before it is stopped, unless the agent's call asks for a limit of its own.",
        "format": "uint64",
        "minimum": 1,
        "title": "Shell command time limit",
        "type": "integer",
        "x-input-label": "Shell command time limit in seconds",
        "x-settings-levels": [
          "Global",
          "Topic",
          "Agent"
        ]
      }
    },
    "panel": "automation",
    "saveRoute": "general",
    "section": "tools"
  },
  {
    "fields": {
      "provider": {
        "default": null,
        "description": "The provider, by id, whose audio API serves speech-to-text and\ntext-to-speech. Unset, the one provider that serves audio does,\nand with several none does until one is chosen.",
        "title": "Voice provider",
        "type": [
          "string",
          "null"
        ],
        "x-input-label": "Voice provider",
        "x-settings-levels": [
          "Global"
        ],
        "x-settings-offers": "voice_provider"
      },
      "speech_model": {
        "default": null,
        "description": "Model id sent with text-to-speech requests, such as tts-1.",
        "title": "Speech model",
        "type": [
          "string",
          "null"
        ],
        "x-input-label": "Speech model",
        "x-settings-levels": [
          "Global"
        ],
        "x-settings-offers": "voice_model"
      },
      "transcription_model": {
        "default": null,
        "description": "Model id sent with speech-to-text requests, such as whisper-1.",
        "title": "Transcription model",
        "type": [
          "string",
          "null"
        ],
        "x-input-label": "Transcription model",
        "x-settings-levels": [
          "Global"
        ],
        "x-settings-offers": "voice_model"
      }
    },
    "panel": "voice",
    "saveRoute": "general",
    "section": "voice"
  }
] as const;
