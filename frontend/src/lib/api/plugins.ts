import type { PluginReplyControl } from "../protocol/PluginReplyControl";
import type { PluginSettingsSectionValues } from "../protocol/PluginSettingsSectionValues";
import type { PluginSummary } from "../protocol/PluginSummary";
import type { ReplyControlResult } from "../protocol/ReplyControlResult";
import * as generated from "../protocol/client";

/** The installed plugins with what each provides and where it is enabled. */
export async function listPlugins(): Promise<PluginSummary[]> {
  const response = await generated.listPlugins();
  return response.plugins;
}

/**
 * Install the package at `sourcePath` (a directory on the gateway's host
 * holding `plugin.toml`); an installed name takes a new revision.
 */
export async function installPlugin(sourcePath: string): Promise<PluginSummary> {
  return generated.installPlugin({ source_path: sourcePath });
}

/** Enable or disable a plugin for the install (`topicId` null) or one topic. */
export async function setPluginEnablement(
  name: string,
  topicId: string | null,
  enabled: boolean,
): Promise<PluginSummary> {
  return generated.setPluginEnablement(name, { topic_id: topicId, enabled });
}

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

/** A control a plugin draws on assistant replies, with the revision that declares it. */
export interface AvailableReplyControl {
  plugin: string;
  revision: number;
  control: PluginReplyControl;
}

/**
 * The reply controls of every plugin that can serve and is enabled for
 * `topicId` (the topic's own answer where it gave one, the install's
 * otherwise). A plugin whose isolate was terminated restarts on its next
 * call, so its controls stay; one that failed to load serves nothing.
 */
export async function listReplyControls(topicId: string | null): Promise<AvailableReplyControl[]> {
  const plugins = await listPlugins();
  return plugins
    .filter((plugin) => plugin.service.state !== "failed" && enabledFor(plugin, topicId))
    .flatMap((plugin) =>
      (plugin.provides.reply_controls ?? []).map((control) => ({
        plugin: plugin.name,
        revision: plugin.revision,
        control,
      })),
    );
}

function enabledFor(plugin: PluginSummary, topicId: string | null): boolean {
  if (topicId !== null && plugin.enabled_topics.includes(topicId)) return true;
  if (topicId !== null && plugin.disabled_topics.includes(topicId)) return false;
  return plugin.enabled_for_install;
}

/** Run a plugin's control on an assistant reply of the conversation. */
export async function invokeReplyControl(
  conversationId: string,
  messageId: string,
  available: AvailableReplyControl,
  text: string | null,
): Promise<ReplyControlResult> {
  return generated.invokeReplyControl(conversationId, messageId, available.plugin, available.control.name, {
    revision: available.revision,
    text,
  });
}
