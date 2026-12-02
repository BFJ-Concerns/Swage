// Generated from the runtime settings schema.
export const settingsControls = [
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
  }
] as const;
