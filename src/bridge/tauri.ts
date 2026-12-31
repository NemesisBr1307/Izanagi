import { Channel, invoke, isTauri } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  AutostartStatusDto,
  CancelExportDto,
  CaptureChangedPayload,
  ConfigChangedPayload,
  ConfigPatchDto,
  ConfigStateDto,
  ConfigUpdatedDto,
  DiagnosticPayload,
  ExportClipRequest,
  ExportClipResponseDto,
  ExportItemDto,
  ExportUpdatedPayload,
  ListThumbnailsRequest,
  MicLevelDto,
  OpenWindowDto,
  PlaybackManifestDto,
  PlaybackManifestRequest,
  QueryTimelineRequest,
  RecordingStateDto,
  SaveLastDto,
  SegmentSealedPayload,
  ShortcutBindingDto,
  SnapshotDto,
  StartMicTestDto,
  StorageChangedPayload,
  SuggestedGameAction,
  ThumbnailsPageDto,
  TimelinePageDto,
} from "./types";

export const CORE_EVENTS = {
  CAPTURE_CHANGED: "capture-changed",
  SEGMENT_SEALED: "segment-sealed",
  STORAGE_CHANGED: "storage-changed",
  EXPORT_PROGRESS: "export-progress",
  EXPORT_FINISHED: "export-finished",
  CONFIG_CHANGED: "config-changed",
  DIAGNOSTIC: "diagnostic",
} as const;

export function isTauriRuntime(): boolean {
  try {
    return isTauri();
  } catch {
    return false;
  }
}

export async function getSnapshot(): Promise<SnapshotDto> {
  return invoke<SnapshotDto>("get_snapshot");
}

export async function setRecording(active: boolean): Promise<RecordingStateDto> {
  return invoke<RecordingStateDto>("set_recording", { active });
}

export async function saveLast(seconds: number, upload = false): Promise<SaveLastDto> {
  return invoke<SaveLastDto>("save_last", { seconds, upload });
}

export async function resolveSuggestedGame(
  exeKey: string,
  displayName: string,
  action: SuggestedGameAction
): Promise<SnapshotDto> {
  return invoke<SnapshotDto>("resolve_suggested_game", {
    exeKey,
    displayName,
    action,
  });
}

export async function queryTimeline(query: QueryTimelineRequest): Promise<TimelinePageDto> {
  return invoke<TimelinePageDto>("query_timeline", { query });
}

export async function listThumbnails(query: ListThumbnailsRequest): Promise<ThumbnailsPageDto> {
  return invoke<ThumbnailsPageDto>("list_thumbnails", { query });
}

export async function getPlaybackManifest(
  query: PlaybackManifestRequest
): Promise<PlaybackManifestDto> {
  return invoke<PlaybackManifestDto>("get_playback_manifest", { query });
}

export async function exportClip(request: ExportClipRequest): Promise<ExportClipResponseDto> {
  return invoke<ExportClipResponseDto>("export_clip", { request });
}

export async function listExports(limit = 50): Promise<ExportItemDto[]> {
  return invoke<ExportItemDto[]>("list_exports", { limit });
}

export async function cancelExport(exportId: string): Promise<CancelExportDto> {
  return invoke<CancelExportDto>("cancel_export", { exportId });
}

export async function revealExport(exportId: string, partIndex?: number): Promise<void> {
  return invoke<void>("reveal_export", {
    exportId,
    partIndex: partIndex ?? null,
  });
}

export async function getConfig(): Promise<ConfigStateDto> {
  return invoke<ConfigStateDto>("get_config");
}

export async function setConfig(
  expectedRevision: string,
  patch: ConfigPatchDto
): Promise<ConfigUpdatedDto> {
  return invoke<ConfigUpdatedDto>("set_config", { expectedRevision, patch });
}

export async function chooseFolder(options?: {
  target?: "buffer_root" | "export_root";
  title?: string;
  initialDir?: string;
}): Promise<string | null> {
  return invoke<string | null>("choose_folder", {
    target: options?.target ?? null,
    title: options?.title ?? null,
    initialDir: options?.initialDir ?? null,
  });
}

export async function chooseGame(options?: {
  title?: string;
  initialDir?: string;
}): Promise<string[]> {
  return invoke<string[]>("choose_game", {
    title: options?.title ?? null,
    initialDir: options?.initialDir ?? null,
  });
}

export async function listWindows(): Promise<OpenWindowDto[]> {
  return invoke<OpenWindowDto[]>("list_windows");
}

export async function setShortcuts(bindings: ShortcutBindingDto[]): Promise<ShortcutBindingDto[]> {
  return invoke<ShortcutBindingDto[]>("set_shortcuts", { bindings });
}

export async function setAutostart(enabled: boolean): Promise<AutostartStatusDto> {
  return invoke<AutostartStatusDto>("set_autostart", { enabled });
}

/**
 * Cria o canal `tauri::ipc::Channel<MicLevelDto>` EXCLUSIVAMENTE sob demanda quando o usuário
 * inicia o teste de microfone (Spec §6.5).
 */
export async function startMicTest(options: {
  monitor?: boolean;
  draftGain: number;
  draftMuted: boolean;
  onLevel: (level: MicLevelDto) => void;
}): Promise<StartMicTestDto> {
  const channel = new Channel<MicLevelDto>();
  channel.onmessage = (msg) => {
    options.onLevel(msg);
  };
  return invoke<StartMicTestDto>("start_mic_test", {
    monitor: options.monitor ?? false,
    draftGain: options.draftGain,
    draftMuted: options.draftMuted,
    onLevel: channel,
  });
}

export async function stopMicTest(testId?: string | null): Promise<boolean> {
  return invoke<boolean>("stop_mic_test", {
    testId: testId ?? null,
  });
}

export async function sendToTray(): Promise<void> {
  return invoke<void>("send_to_tray");
}

export type CoreEventUnion =
  | { kind: "capture-changed"; payload: CaptureChangedPayload }
  | { kind: "segment-sealed"; payload: SegmentSealedPayload }
  | { kind: "storage-changed"; payload: StorageChangedPayload }
  | { kind: "export-progress"; payload: ExportUpdatedPayload }
  | { kind: "export-finished"; payload: ExportUpdatedPayload }
  | { kind: "config-changed"; payload: ConfigChangedPayload }
  | { kind: "diagnostic"; payload: DiagnosticPayload };

/**
 * Assina todos os 7 eventos autoritativos do Tauri antes de buscar `get_snapshot`.
 * Limpeza idempotente segura sob React 19 StrictMode.
 */
export async function subscribeCoreEvents(
  onEvent: (event: CoreEventUnion) => void
): Promise<() => void> {
  if (!isTauriRuntime()) {
    return () => {};
  }

  let disposed = false;
  const unlisteners: UnlistenFn[] = [];

  const register = async <T,>(
    eventName: string,
    wrap: (payload: T) => CoreEventUnion
  ): Promise<void> => {
    const unlisten = await listen<T>(eventName, (ev) => {
      if (!disposed) {
        onEvent(wrap(ev.payload));
      }
    });
    if (disposed) {
      unlisten();
    } else {
      unlisteners.push(unlisten);
    }
  };

  await Promise.all([
    register<CaptureChangedPayload>(CORE_EVENTS.CAPTURE_CHANGED, (payload) => ({
      kind: "capture-changed",
      payload,
    })),
    register<SegmentSealedPayload>(CORE_EVENTS.SEGMENT_SEALED, (payload) => ({
      kind: "segment-sealed",
      payload,
    })),
    register<StorageChangedPayload>(CORE_EVENTS.STORAGE_CHANGED, (payload) => ({
      kind: "storage-changed",
      payload,
    })),
    register<ExportUpdatedPayload>(CORE_EVENTS.EXPORT_PROGRESS, (payload) => ({
      kind: "export-progress",
      payload,
    })),
    register<ExportUpdatedPayload>(CORE_EVENTS.EXPORT_FINISHED, (payload) => ({
      kind: "export-finished",
      payload,
    })),
    register<ConfigChangedPayload>(CORE_EVENTS.CONFIG_CHANGED, (payload) => ({
      kind: "config-changed",
      payload,
    })),
    register<DiagnosticPayload>(CORE_EVENTS.DIAGNOSTIC, (payload) => ({
      kind: "diagnostic",
      payload,
    })),
  ]);

  return () => {
    if (disposed) return;
    disposed = true;
    while (unlisteners.length > 0) {
      const fn = unlisteners.pop();
      try {
        fn?.();
      } catch {
        // Ignora falhas de limpeza durante destruição da janela
      }
    }
  };
}
