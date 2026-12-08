import type { OfferedReplyControl } from "../protocol/OfferedReplyControl";
import type { PluginInstallEnablement } from "../protocol/PluginInstallEnablement";
import type { PluginSettingsSectionValues } from "../protocol/PluginSettingsSectionValues";
import type { PluginSummary } from "../protocol/PluginSummary";
import type { ReplyControlOutcome } from "../protocol/ReplyControlOutcome";
import * as generated from "../protocol/client";

/** The installed plugins with what each provides and where it is enabled. */
export async function listPlugins(): Promise<PluginSummary[]> {
  const response = await generated.listPlugins();
  return response.plugins;
}

/**
 * Install the package at `sourcePath` (a directory on the gateway's host
 * holding `plugin.toml`) and enable it where `enable` says; an installed
 * name takes a new revision.
 */
export async function installPlugin(sourcePath: string, enable: PluginInstallEnablement): Promise<PluginSummary> {
  return generated.installPlugin({ source_path: sourcePath, enable });
}

/** Enable or disable a plugin for the install (`topicId` null) or one topic. */
export async function setPluginEnablement(
  name: string,
  topicId: string | null,
  enabled: boolean,
): Promise<PluginSummary> {
  return generated.setPluginEnablement(name, { topic_id: topicId, enabled });
}

export const setPluginSecretBinding = generated.setPluginSecretBinding;
export const listPluginSecrets = generated.listSecrets;

/** A plugin settings section's values, with the plugin revision serving. */
export async function getPluginSettingsSection(
  name: string,
  section: string,
): Promise<PluginSettingsSectionValues> {
  return generated.getPluginSettingsSection(name, section);
}

/**
 * Replace a plugin settings section's values, edited against `values.revision`;
 * the gateway refuses a stale revision or a value outside the declaration.
 */
export async function savePluginSettingsSection(
  name: string,
  section: string,
  values: PluginSettingsSectionValues,
): Promise<PluginSettingsSectionValues> {
  return generated.savePluginSettingsSection(name, section, values);
}

export type AvailableReplyControl = OfferedReplyControl;

/** The gateway's reply controls for this conversation. */
export async function listReplyControls(conversationId: string): Promise<AvailableReplyControl[]> {
  return (await generated.listReplyControls(conversationId)).controls;
}

/** Run the offered control on an assistant reply of the conversation. */
export async function invokeReplyControl(
  conversationId: string,
  messageId: string,
  available: AvailableReplyControl,
  text: string | null,
): Promise<ReplyControlOutcome> {
  return generated.invokeOfferedReplyControl(conversationId, messageId, available.function, {
    binding: available.binding,
    text,
  });
}
