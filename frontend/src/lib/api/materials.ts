import type {
  CreateMaterialRequest,
  MaterialRecord,
} from "../types";
import * as generated from "../protocol/client";
import { gatewayRequestInit } from "../protocol/client";
import type { MaterialTitle } from "../protocol/MaterialTitle";
import { ApiError } from "./error";

let baseUrl = "";

export function setMaterialsBaseUrl(url: string): void {
  baseUrl = url;
}

async function request(
  path: string,
  method: string,
  body?: unknown,
): Promise<Response> {
  const response = await fetch(`${baseUrl}${path}`, gatewayRequestInit(method, body));
  if (!response.ok) {
    throw await ApiError.fromResponse(response, method, path);
  }
  return response;
}

export async function listTopicMaterials(topicId: string): Promise<MaterialRecord[]> {
  const response = await request(`/api/topics/${topicId}/materials`, "GET");
  const body = (await response.json()) as { materials: MaterialRecord[] };
  return body.materials;
}

/** What is attached to the session now, by title and without its text. */
export async function listAttachedMaterials(sessionId: string): Promise<MaterialTitle[]> {
  return (await generated.listAttachedMaterials(sessionId)).materials;
}

export async function createMaterial(
  requestBody: CreateMaterialRequest,
): Promise<MaterialRecord> {
  const response = await request("/api/materials", "POST", requestBody);
  return response.json() as Promise<MaterialRecord>;
}

export async function archiveMaterial(materialId: string): Promise<MaterialRecord> {
  const response = await request(`/api/materials/${materialId}/archive`, "POST");
  return response.json() as Promise<MaterialRecord>;
}
