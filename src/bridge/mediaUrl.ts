/**
 * Construtor centralizado e estrito de URLs para o protocolo local `izanagi-media`
 * (Spec §5.2 — exatamente alinhado às rotas de `src-tauri/src/media.rs`).
 */
export const MEDIA_PROTOCOL_ORIGIN = "http://izanagi-media.localhost";

const SAFE_V1_ROUTE_RE =
  /^\/v1\/\d{1,20}\/[1-9]\d{0,18}\/(?:video\/(?:init\.mp4|[1-9]\d{0,18}\.m4s)|audio\/(?:init\.mp4|[1-9]\d{0,18}\.m4s)|thumbs\/[1-9]\d{0,18}\.jpg)$/;

function assertStrictUnsignedDecimal(value: string, label: string, allowZero: boolean): string {
  const trimmed = value.trim();
  const re = allowZero ? /^\d{1,20}$/ : /^[1-9]\d{0,18}$/;
  if (!re.test(trimmed)) {
    throw new Error(`Parâmetro inválido para URL de mídia (${label}): ${value}`);
  }
  return trimmed;
}

export function resolveMediaUrl(rawPathOrUrl: string): string {
  const trimmed = rawPathOrUrl.trim();
  if (trimmed.startsWith(`${MEDIA_PROTOCOL_ORIGIN}/`)) {
    const path = trimmed.slice(MEDIA_PROTOCOL_ORIGIN.length);
    if (!SAFE_V1_ROUTE_RE.test(path)) {
      throw new Error(`Rota de mídia rejeitada por validação estrita: ${rawPathOrUrl}`);
    }
    return trimmed;
  }
  if (!SAFE_V1_ROUTE_RE.test(trimmed)) {
    throw new Error(`Caminho de mídia rejeitado por validação estrita: ${rawPathOrUrl}`);
  }
  return `${MEDIA_PROTOCOL_ORIGIN}${trimmed}`;
}

export function buildVideoInitUrl(storageGeneration: string, sessionId: string): string {
  const gen = assertStrictUnsignedDecimal(storageGeneration, "storageGeneration", true);
  const sid = assertStrictUnsignedDecimal(sessionId, "sessionId", false);
  return `${MEDIA_PROTOCOL_ORIGIN}/v1/${gen}/${sid}/video/init.mp4`;
}

export function buildAudioInitUrl(storageGeneration: string, sessionId: string): string {
  const gen = assertStrictUnsignedDecimal(storageGeneration, "storageGeneration", true);
  const sid = assertStrictUnsignedDecimal(sessionId, "sessionId", false);
  return `${MEDIA_PROTOCOL_ORIGIN}/v1/${gen}/${sid}/audio/init.mp4`;
}

export function buildVideoSegmentUrl(
  storageGeneration: string,
  sessionId: string,
  segmentId: string
): string {
  const gen = assertStrictUnsignedDecimal(storageGeneration, "storageGeneration", true);
  const sid = assertStrictUnsignedDecimal(sessionId, "sessionId", false);
  const seg = assertStrictUnsignedDecimal(segmentId, "segmentId", false);
  return `${MEDIA_PROTOCOL_ORIGIN}/v1/${gen}/${sid}/video/${seg}.m4s`;
}

export function buildAudioSegmentUrl(
  storageGeneration: string,
  sessionId: string,
  segmentId: string
): string {
  const gen = assertStrictUnsignedDecimal(storageGeneration, "storageGeneration", true);
  const sid = assertStrictUnsignedDecimal(sessionId, "sessionId", false);
  const seg = assertStrictUnsignedDecimal(segmentId, "segmentId", false);
  return `${MEDIA_PROTOCOL_ORIGIN}/v1/${gen}/${sid}/audio/${seg}.m4s`;
}

export function buildThumbnailUrl(
  storageGeneration: string,
  sessionId: string,
  thumbnailId: string
): string {
  const gen = assertStrictUnsignedDecimal(storageGeneration, "storageGeneration", true);
  const sid = assertStrictUnsignedDecimal(sessionId, "sessionId", false);
  const tid = assertStrictUnsignedDecimal(thumbnailId, "thumbnailId", false);
  return `${MEDIA_PROTOCOL_ORIGIN}/v1/${gen}/${sid}/thumbs/${tid}.jpg`;
}
