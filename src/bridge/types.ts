export type SuggestedGameAction = "allow_and_record" | "block" | "ignore";

export interface SuggestedGameInfo {
  exe_key: string;
  display_name: string;
  has_graphics_dll?: boolean;
  has_audio_activity?: boolean;
}

export interface SnapshotDto {
  protocolVersion: number;
  eventSeq: string;
  configRevision: string;
  recordingActive: boolean;
  activePlanCount: number;
  activeExportIds: string[];
  discordRpcCompiled: boolean;
  driveCompiled: boolean;
  lastSaveLastSeconds: number | null;
  captureDiagnostic: string | null;
  managedBytes: string;
  freeVolumeBytes: string;
  activeSessionId: string | null;
  activeGameName: string | null;
  activeSessionState: string | null;
  pendingSuggestedGame: SuggestedGameInfo | null;
  readySegmentsCount: string;
  latestSegmentId: string;
  storageGeneration: string;
  bufferRoot: string;
  exportRoot: string;
}

export interface RecordingStateDto {
  recordingActive: boolean;
}

export interface SaveLastDto {
  seconds: number;
  upload: boolean;
}

export interface TimelineCursorDto {
  startUtcMs: string;
  segmentId: string;
}

export interface QueryTimelineRequest {
  fromUtcMs: string;
  toUtcMs: string;
  cursor?: TimelineCursorDto | null;
  limit?: number;
}

export interface TimelineSegmentDto {
  segmentId: string;
  sessionId: string;
  seq: number;
  runNo: number;
  breakReason: string;
  startMs: string;
  endMs: string;
  startUtcMs: string;
  endUtcMs: string;
  sizeBytes: string;
  sourceMask: number;
  gameId: string;
  exeKey: string;
  gameDisplayName: string;
  gameColorRgb: number;
  sessionState: string;
  width: number;
  height: number;
}

export interface TimelinePageDto {
  storageGeneration: string;
  items: TimelineSegmentDto[];
  nextCursor: TimelineCursorDto | null;
  hasMore: boolean;
}

export interface ThumbnailCursorDto {
  timestampMs: string;
  thumbnailId: string;
}

export interface ListThumbnailsRequest {
  sessionId: string;
  fromMs: string;
  toMs: string;
  cursor?: ThumbnailCursorDto | null;
  limit?: number;
}

export interface ThumbnailItemDto {
  thumbnailId: string;
  segmentId: string;
  sessionId: string;
  timestampMs: string;
  width: number;
  height: number;
  sizeBytes: string;
  url: string;
}

export interface ThumbnailsPageDto {
  storageGeneration: string;
  items: ThumbnailItemDto[];
  nextCursor: ThumbnailCursorDto | null;
  hasMore: boolean;
}

export interface PlaybackManifestRequest {
  sessionId: string;
  afterSeq?: number | null;
  limit?: number;
}

export interface PlaybackRunInfoDto {
  runNo: number;
  firstSeq: number;
  lastSeq: number;
  startMs: string;
  endMs: string;
  breakReason?: string;
  metadataVersion?: number;
  primingSamples: number;
}

export interface PlaybackSegmentDto {
  segmentId: string;
  seq: number;
  runNo: number;
  breakReason?: string;
  startMs: string;
  endMs: string;
  startUtcMs: string;
  endUtcMs: string;
  sizeBytes: string;
  sourceMask: number;
  audioTrimStartSamples?: number;
  audioTrimEndSamples?: number;
  metadataVersion?: number;
  videoUrl: string;
  audioUrl: string;
}

export interface PlaybackManifestDto {
  storageGeneration: string;
  sessionId: string;
  sessionState?: string;
  configHash?: string;
  width: number;
  height: number;
  videoCodec: string;
  audioCodec: string;
  videoInitUrl: string;
  audioInitUrl: string;
  runs: PlaybackRunInfoDto[];
  segments: PlaybackSegmentDto[];
  nextAfterSeq: number | null;
  hasMore: boolean;
}

export type ExportModeName = "mixed" | "editing";
export type MultiRunStrategyName = "compact" | "split_by_run_no";

export interface ExportClipRequest {
  sessionId: string;
  gameName: string;
  inMs: string;
  outMs: string;
  mode: ExportModeName;
  localPath?: string | null;
  strategy?: MultiRunStrategyName | null;
  requestKey?: string | null;
  planOnly?: boolean;
}

export interface ExportClipResponseDto {
  exportId: string;
  planId: string;
  requestKey: string;
  state: string;
  actualInMs: string;
  actualOutMs: string;
  compactedPauseMs: string;
  runCount: number;
  estimatedOutputBytes: string;
  requiresMultiRunConfirmation: boolean;
}

export interface ExportOutputFileDto {
  path: string;
  exists: boolean;
}

export interface ExportItemDto {
  exportId: string;
  requestKey: string;
  sessionId: string | null;
  gameName: string;
  inMs: string;
  outMs: string;
  actualInMs: string | null;
  actualOutMs: string | null;
  mode: string;
  strategy?: string;
  state: string;
  localPath: string;
  outputPaths: string[];
  outputFiles?: ExportOutputFileDto[];
  localSizeBytes: string | null;
  errorCode: string | null;
  uploadState?: string;
  createdUtcMs?: string;
  updatedUtcMs?: string;
}

export interface CancelExportDto {
  exportId: string;
  deletedPlanningRow: boolean;
  tailSnapshotRemoved: boolean;
}

export type ShortcutActionName = "save_last" | "toggle_recording" | "open_ui";

export interface ShortcutModifiersDto {
  ctrl: boolean;
  alt: boolean;
  shift: boolean;
  win: boolean;
}

export interface ShortcutBindingDto {
  id: number;
  action: ShortcutActionName;
  modifiers: ShortcutModifiersDto;
  vk: number;
  label: string;
}

export interface GameRecordDto {
  game_id: number;
  exe_key: string;
  display_name: string;
  color_rgb: number;
}

export interface CatalogGameRuleDto {
  exe_key: string;
  display_name: string;
}

export interface AudioMixConfigDto {
  game_gain: number;
  discord_gain: number;
  mic_gain: number;
  game_muted: boolean;
  discord_muted: boolean;
  mic_muted: boolean;
  microphone_enabled: boolean;
  [extraKey: string]: unknown;
}

export interface AppConfigDto {
  revision: number;
  buffer_root: string;
  export_root: string;
  max_width: number;
  max_height: number;
  fps: number;
  video_bitrate_bps: number;
  aac_bitrate_bps: number;
  retention_secs: number;
  max_buffer_bytes: number;
  min_free_reserve_bytes: number;
  pause_resource_release_ms: number;
  stability_ms: number;
  reconcile_interval_ms: number;
  strict_mode: boolean;
  auto_record_on_start: boolean;
  pause_when_minimized: boolean;
  pause_on_focus_loss: boolean;
  allow_software_h264: boolean;
  ultrawide_16_9_crop: boolean;
  audio: AudioMixConfigDto;
  allowlist: string[];
  blocklist: string[];
  known_catalog: CatalogGameRuleDto[];
  [extraKey: string]: unknown;
}

export interface ConfigPatchDto {
  buffer_root?: string;
  export_root?: string;
  max_width?: number;
  max_height?: number;
  fps?: number;
  video_bitrate_bps?: number;
  aac_bitrate_bps?: number;
  retention_secs?: number;
  max_buffer_bytes?: number;
  min_free_reserve_bytes?: number;
  pause_resource_release_ms?: number;
  stability_ms?: number;
  strict_mode?: boolean;
  auto_record_on_start?: boolean;
  pause_when_minimized?: boolean;
  pause_on_focus_loss?: boolean;
  allow_software_h264?: boolean;
  ultrawide_16_9_crop?: boolean;
  audio?: AudioMixConfigDto;
  allowlist?: string[];
  blocklist?: string[];
  known_catalog?: CatalogGameRuleDto[];
}

export interface AutostartStatusDto {
  enabled: boolean;
  registered_command: string | null;
  current_exe_command: string | null;
  path_matches_current_exe: boolean;
}

export interface ConfigStateDto {
  config: AppConfigDto;
  shortcuts: ShortcutBindingDto[];
  games: GameRecordDto[];
  managedBytes: string;
  freeVolumeBytes: string;
  autostart: AutostartStatusDto | null;
}

export interface ConfigUpdatedDto {
  config: AppConfigDto;
  storageGeneration: string;
}

export interface OpenWindowDto {
  title: string;
  exeName: string;
  exePath: string;
}

export type VuBandName = "silence" | "green" | "yellow" | "red";

export interface MicLevelDto {
  testId: string;
  dbfs: number | null;
  peakHoldDbfs: number | null;
  normalizedLevel: number;
  normalizedPeakHold: number;
  band: VuBandName;
  clipping: boolean;
  readout: string;
  deviceName: string | null;
  usingActiveCapture: boolean;
  error: string | null;
}

export interface StartMicTestDto {
  testId: string;
}

export interface CaptureChangedPayload {
  seq: string;
  recordingActive: boolean | null;
  sessionId: string | null;
  sessionState: string | null;
  activeGameName: string | null;
  runNo: number | null;
  storageGeneration: string | null;
}

export interface SegmentSealedPayload {
  seq: string;
  sessionId: string;
  segmentId: string;
  segmentSeq: number;
  runNo: number;
  startMs: string;
  endMs: string;
  thumbnailsWritten: number;
}

export interface StorageChangedPayload {
  seq: string;
  storageGeneration: string;
  bufferRoot: string;
  freeVolumeBytes: string;
}

export interface ExportUpdatedPayload {
  seq: string;
  exportId: string;
  state: string;
}

export interface ConfigChangedPayload {
  seq: string;
  revision: string;
  storageGeneration: string;
}

export interface DiagnosticPayload {
  seq: string;
  message: string;
}

export type AppTab = "timeline" | "exports" | "settings";

export type CaptureTone = "recording" | "paused" | "idle" | "warning" | "error";

export interface CaptureStatusView {
  label: string;
  detail: string;
  tone: CaptureTone;
  isLiveRecording: boolean;
  isManuallyPaused: boolean;
  capabilityNotices: string[];
}

export function parseDecimalBigInt(raw: string | null | undefined, fallback = 0n): bigint {
  if (!raw) return fallback;
  const trimmed = raw.trim();
  if (!/^-?\d+$/.test(trimmed)) return fallback;
  try {
    return BigInt(trimmed);
  } catch {
    return fallback;
  }
}

export function bigIntToSafeNumber(value: bigint): number {
  const maxSafe = BigInt(Number.MAX_SAFE_INTEGER);
  const minSafe = BigInt(Number.MIN_SAFE_INTEGER);
  if (value > maxSafe) return Number.MAX_SAFE_INTEGER;
  if (value < minSafe) return Number.MIN_SAFE_INTEGER;
  return Number(value);
}

export function parseDecimalMs(raw: string | null | undefined): number {
  return bigIntToSafeNumber(parseDecimalBigInt(raw, 0n));
}

export function compareDecimalStrings(a: string, b: string): number {
  const ba = parseDecimalBigInt(a, 0n);
  const bb = parseDecimalBigInt(b, 0n);
  if (ba < bb) return -1;
  if (ba > bb) return 1;
  return 0;
}

/**
 * Traduz o estado autoritativo do ator e o diagnóstico do núcleo em rótulos
 * padronizados da Spec §6.2 (sempre combinando cor, símbolo e texto).
 */
export function describeCaptureStatus(snapshot: SnapshotDto | null): CaptureStatusView {
  if (!snapshot) {
    return {
      label: "Conectando ao núcleo",
      detail: "Aguardando snapshot inicial do motor de gravação",
      tone: "idle",
      isLiveRecording: false,
      isManuallyPaused: false,
      capabilityNotices: [],
    };
  }

  const rawState = (snapshot.activeSessionState ?? "").trim().toLowerCase();
  const diag = (snapshot.captureDiagnostic ?? "").trim();
  const diagLower = diag.toLowerCase();
  const capabilityNotices: string[] = [];

  if (diagLower.includes("borda") || diagLower.includes("border")) {
    capabilityNotices.push("Borda obrigatória WGC ativa neste sistema Windows.");
  }
  if (
    diagLower.includes("20348") ||
    diagLower.includes("loopback") ||
    diagLower.includes("modo reduzido")
  ) {
    capabilityNotices.push(
      "Modo reduzido: loopback por processo indisponível nesta build (vídeo e microfone opcional)."
    );
  }
  if (diagLower.includes("media feature pack")) {
    capabilityNotices.push(
      "Windows edição N detectado: verifique o Media Feature Pack para D3D11/Media Foundation."
    );
  }

  if (!snapshot.recordingActive) {
    return {
      label: "Pausado manualmente",
      detail: "Captura desarmada; a sessão anterior foi selada. Retome para rearmar a detecção.",
      tone: "paused",
      isLiveRecording: false,
      isManuallyPaused: true,
      capabilityNotices,
    };
  }

  if (rawState.includes("protected") || diagLower.includes("protegido") || diagLower.includes("drm")) {
    return {
      label: "Conteúdo protegido",
      detail: diag || "A janela autorizada reportou proteção de conteúdo (WGC).",
      tone: "error",
      isLiveRecording: false,
      isManuallyPaused: false,
      capabilityNotices,
    };
  }

  if (rawState.includes("space") || diagLower.includes("espaço") || diagLower.includes("storage")) {
    return {
      label: "Falta de espaço",
      detail: diag || "Reserva mínima livre do volume atingida; captura pausada.",
      tone: "error",
      isLiveRecording: false,
      isManuallyPaused: false,
      capabilityNotices,
    };
  }

  if (
    rawState.includes("device") ||
    diagLower.includes("dispositivo indisponível") ||
    diagLower.includes("device_lost")
  ) {
    return {
      label: "Dispositivo indisponível",
      detail: diag || "GPU ou interface de captura temporariamente indisponível.",
      tone: "error",
      isLiveRecording: false,
      isManuallyPaused: false,
      capabilityNotices,
    };
  }

  if (rawState.includes("suspend") || rawState.includes("sleep")) {
    return {
      label: "Suspensão do sistema",
      detail: "Sessão pausada durante suspensão de energia do Windows.",
      tone: "warning",
      isLiveRecording: false,
      isManuallyPaused: false,
      capabilityNotices,
    };
  }

  if (rawState.includes("lock")) {
    return {
      label: "Sessão bloqueada",
      detail: "Captura suspensa enquanto a estação de trabalho está bloqueada.",
      tone: "warning",
      isLiveRecording: false,
      isManuallyPaused: false,
      capabilityNotices,
    };
  }

  if (rawState.includes("minimized") || rawState === "paused_minimized") {
    return {
      label: "Pausado (jogo minimizado)",
      detail: snapshot.activeGameName
        ? `${snapshot.activeGameName} está minimizado; gravação retomará ao restaurar a janela.`
        : "Janela do jogo minimizada.",
      tone: "warning",
      isLiveRecording: false,
      isManuallyPaused: false,
      capabilityNotices,
    };
  }

  if (rawState.includes("focus") || rawState === "paused_focus") {
    return {
      label: "Pausado (perda de foco)",
      detail: snapshot.activeGameName
        ? `${snapshot.activeGameName} perdeu o foco conforme sua política de pausa.`
        : "Janela sem foco.",
      tone: "warning",
      isLiveRecording: false,
      isManuallyPaused: false,
      capabilityNotices,
    };
  }

  if (rawState.includes("background") || rawState === "recording_background") {
    return {
      label: "Gravando em segundo plano",
      detail: snapshot.activeGameName
        ? `${snapshot.activeGameName} sem foco com captura WGC por janela mantida.`
        : "Captura mantida em segundo plano.",
      tone: "recording",
      isLiveRecording: true,
      isManuallyPaused: false,
      capabilityNotices,
    };
  }

  if (rawState === "recording" && snapshot.activeSessionId) {
    return {
      label: "Gravando",
      detail: snapshot.activeGameName
        ? `Capturando janela autorizada de ${snapshot.activeGameName}.`
        : "Captura ativa em andamento.",
      tone: "recording",
      isLiveRecording: true,
      isManuallyPaused: false,
      capabilityNotices,
    };
  }

  if (rawState === "paused") {
    return {
      label: "Pausado",
      detail: diag || "Sessão temporariamente pausada pelo ator de captura.",
      tone: "warning",
      isLiveRecording: false,
      isManuallyPaused: false,
      capabilityNotices,
    };
  }

  return {
    label: "Aguardando jogo",
    detail: "Detector armado; iniciará gravação assim que uma janela de jogo autorizada estiver ativa.",
    tone: "idle",
    isLiveRecording: false,
    isManuallyPaused: false,
    capabilityNotices,
  };
}

export function translateExportStatePtBr(state: string): string {
  switch (state) {
    case "planning":
      return "Planejando";
    case "awaiting_tail":
      return "Aguardando cauda";
    case "queued":
      return "Na fila";
    case "remuxing":
      return "Remuxando";
    case "local_ready":
      return "Pronto";
    case "failed":
      return "Falhou";
    case "cancelled":
      return "Cancelado";
    default:
      return state;
  }
}

export function translateBreakReasonPtBr(reason: string): string {
  switch (reason.toLowerCase()) {
    case "initial":
      return "Início da sessão";
    case "focus":
      return "Perda de foco / pausa deliberada";
    case "minimized":
      return "Jogo minimizado";
    case "manual":
      return "Pausa manual";
    case "lock":
      return "Bloqueio do Windows";
    case "suspend":
      return "Suspensão do sistema";
    case "device":
      return "Reinício de dispositivo gráfico";
    case "loss":
      return "Perda de captura / mídia";
    case "protected":
      return "Conteúdo protegido";
    case "space":
      return "Pressão de espaço em disco";
    default:
      return reason || "Pausa na gravação";
  }
}
