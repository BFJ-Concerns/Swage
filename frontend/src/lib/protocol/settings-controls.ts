// Generated from the runtime settings schema.
export const settingsControls = [
  {
    "fields": {
      "accepted_schemes": {
        "default": [
          "https",
          "data"
        ],
        "description": "Allowed URI schemes, one per line without a colon. Defaults: https and data. Saved changes apply to new turns; provider restrictions still apply.",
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
        ]
      }
    },
    "panel": "automation",
    "saveRoute": "general",
    "section": "attachments"
  },
  {
    "fields": {
      "model": {
        "default": "",
        "description": "The model that answers for a request an unattended session's grants do not cover — a file outside its granted locations — allowing or refusing it with a reason. Name a model from the catalogue; leave empty for no judge, and such requests are refused.",
        "title": "Judge model",
        "type": "string",
        "x-input-label": "Judge model",
        "x-settings-levels": [
          "Global"
        ]
      }
    },
    "panel": "automation",
    "saveRoute": "general",
    "section": "judge"
  },
  {
    "fields": {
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
        ]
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
        ]
      }
    },
    "panel": "voice",
    "saveRoute": "general",
    "section": "voice"
  }
] as const;
