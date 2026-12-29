import type { OfferedReplyControl } from "../protocol/OfferedReplyControl";
import type { PluginControlPreview } from "../protocol/PluginControlPreview";
import type { PluginInstallEnablement } from "../protocol/PluginInstallEnablement";
import type { PluginSummary } from "../protocol/PluginSummary";
import type { PluginListResponse } from "../protocol/PluginListResponse";
import type { ReplyControlOutcome } from "../protocol/ReplyControlOutcome";
import * as generated from "../protocol/client";

/** The installed plugins with what each provides and where it is enabled. */
export async function listPlugins(topicId?: string | null): Promise<PluginSummary[]> {
  const response = await generated.listPlugins(topicId);
  return response.plugins;
}

/**
 * The installed plugins, and the wrappers placed around every call the
 * install makes to a provider as the gateway read them when it started,
 * each with why it cannot serve where it cannot: one reading of both.
 */
export async function readPluginListing(): Promise<PluginListResponse> {
  return generated.listPlugins();
}

/**
 * Install the package at `sourcePath` (a directory on the gateway's host
 * holding `plugin.toml`) and enable it where `enable` says; an installed
 * name takes a new revision. `shown` is the preview the person was shown,
 * made with `topicId` chosen on the page: the gateway refuses the install
 * where the package would now be previewed differently.
 */
export async function installPlugin(
  sourcePath: string,
  enable: PluginInstallEnablement,
  topicId: string | null,
  shown: PluginControlPreview,
): Promise<PluginSummary> {
  return generated.installPlugin({ source_path: sourcePath, enable, shown_topic_id: topicId, shown });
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

export const getPluginSettingsSection = generated.getPluginSettingsSection;
export const savePluginSettingsSection = generated.savePluginSettingsSection;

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
