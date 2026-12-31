import { useCallback, useEffect, useReducer, useRef } from "react";
import {
  getSnapshot,
  isTauriRuntime,
  listExports,
  saveLast,
  sendToTray,
  setRecording,
  subscribeCoreEvents,
  type CoreEventUnion,
} from "../bridge/tauri";
import {
  parseDecimalBigInt,
  translateExportStatePtBr,
  type ExportItemDto,
  type SegmentSealedPayload,
  type SnapshotDto,
} from "../bridge/types";

export interface FeedbackNotice {
  id: number;
  tone: "info" | "success" | "warning" | "error";
  message: string;
}

export interface CoreSyncState {
  runtimeAvailable: boolean;
  loading: boolean;
  snapshot: SnapshotDto | null;
  lastAppliedSeq: bigint;
  needsReconcile: boolean;
  reconcileVersion: number;
  storageGenerationVersion: number;
  configChangedVersion: number;
  lastSealedSegment: SegmentSealedPayload | null;
  recentExports: ExportItemDto[];
  exportNoticeById: Record<string, string>;
  feedback: FeedbackNotice | null;
  pendingAction: "recording" | "save_last" | "tray" | null;
}

export type CoreSyncAction =
  | { type: "SNAPSHOT_LOADED"; snapshot: SnapshotDto; bufferedEvents: CoreEventUnion[] }
  | { type: "CORE_EVENT"; event: CoreEventUnion }
  | { type: "EXPORTS_LOADED"; items: ExportItemDto[] }
  | { type: "SET_PENDING_ACTION"; action: CoreSyncState["pendingAction"] }
  | { type: "SET_FEEDBACK"; feedback: FeedbackNotice | null }
  | { type: "RECONCILE_STARTED" }
  | { type: "LOAD_ERROR"; message: string };

let nextFeedbackId = 1;

export function makeFeedback(
  tone: FeedbackNotice["tone"],
  message: string
): FeedbackNotice {
  return { id: nextFeedbackId++, tone, message };
}

export function createInitialCoreSyncState(runtimeAvailable: boolean): CoreSyncState {
  return {
    runtimeAvailable,
    loading: runtimeAvailable,
    snapshot: null,
    lastAppliedSeq: 0n,
    needsReconcile: false,
    reconcileVersion: 0,
    storageGenerationVersion: 0,
    configChangedVersion: 0,
    lastSealedSegment: null,
    recentExports: [],
    exportNoticeById: {},
    feedback: null,
    pendingAction: null,
  };
}

/**
 * Aplica um único evento autoritativo do Tauri com verificação estrita de
 * monotonicidade (`seq`), detecção de lacuna e mudança de `storageGeneration`.
 */
export function applyCoreEventToState(
  state: CoreSyncState,
  event: CoreEventUnion
): CoreSyncState {
  const evSeq = parseDecimalBigInt(event.payload.seq, 0n);

  // Descarta eventos antigos ou já incorporados pelo snapshot autoritativo.
  if (evSeq <= state.lastAppliedSeq) {
    return state;
  }

  // Detecta lacuna de sequência (ex.: backpressure ou reinício de sink) -> pede reconciliação.
  const hasSeqGap = state.lastAppliedSeq > 0n && evSeq > state.lastAppliedSeq + 1n;

  let nextSnapshot = state.snapshot;
  let storageGenerationVersion = state.storageGenerationVersion;
  let configChangedVersion = state.configChangedVersion;
  let needsReconcile = state.needsReconcile || hasSeqGap;
  let lastSealedSegment = state.lastSealedSegment;
  let exportNoticeById = state.exportNoticeById;
  let feedback = state.feedback;

  switch (event.kind) {
    case "capture-changed": {
      if (nextSnapshot) {
        const genChanged =
          event.payload.storageGeneration !== null &&
          event.payload.storageGeneration !== nextSnapshot.storageGeneration;
        if (genChanged) {
          storageGenerationVersion += 1;
          needsReconcile = true;
        }
        const clearSession = genChanged || event.payload.recordingActive === false ||
          ["armed", "candidate", "disarmed", "closed", "interrupted", "fault"].includes(event.payload.sessionState ?? "");
        nextSnapshot = {
          ...nextSnapshot,
          recordingActive:
            event.payload.recordingActive !== null
              ? event.payload.recordingActive
              : nextSnapshot.recordingActive,
          activeSessionId: clearSession ? null : event.payload.sessionId ?? nextSnapshot.activeSessionId,
          activeSessionState:
            event.payload.sessionState !== null
              ? event.payload.sessionState
              : nextSnapshot.activeSessionState,
          activeGameName: clearSession ? null : event.payload.activeGameName ?? nextSnapshot.activeGameName,
          storageGeneration:
            event.payload.storageGeneration !== null
              ? event.payload.storageGeneration
              : nextSnapshot.storageGeneration,
        };
      }
      break;
    }

    case "segment-sealed": {
      lastSealedSegment = event.payload;
      if (nextSnapshot) {
        const nextCount = parseDecimalBigInt(nextSnapshot.readySegmentsCount, 0n) + 1n;
        nextSnapshot = {
          ...nextSnapshot,
          readySegmentsCount: nextCount.toString(),
          latestSegmentId: event.payload.segmentId,
        };
      }
      break;
    }

    case "storage-changed": {
      const genChanged =
        nextSnapshot !== null &&
        event.payload.storageGeneration !== nextSnapshot.storageGeneration;
      if (genChanged) {
        storageGenerationVersion += 1;
      }
      needsReconcile = true;
      if (nextSnapshot) {
        nextSnapshot = {
          ...nextSnapshot,
          storageGeneration: event.payload.storageGeneration,
          bufferRoot: event.payload.bufferRoot,
          freeVolumeBytes: event.payload.freeVolumeBytes,
        };
      }
      feedback = makeFeedback("info", "Pasta ou geração do buffer atualizada; recarregando índice.");
      break;
    }

    case "export-progress": {
      const label = translateExportStatePtBr(event.payload.state);
      exportNoticeById = {
        ...exportNoticeById,
        [event.payload.exportId]: event.payload.state,
      };
      feedback = makeFeedback(
        "info",
        `Exportação #${event.payload.exportId}: ${label}.`
      );
      break;
    }

    case "export-finished": {
      const label = translateExportStatePtBr(event.payload.state);
      exportNoticeById = {
        ...exportNoticeById,
        [event.payload.exportId]: event.payload.state,
      };
      const tone =
        event.payload.state === "local_ready"
          ? "success"
          : event.payload.state === "failed"
            ? "error"
            : "warning";
      feedback = makeFeedback(
        tone,
        event.payload.state === "local_ready"
          ? `Clipe #${event.payload.exportId} exportado com sucesso.`
          : `Exportação #${event.payload.exportId}: ${label}.`
      );
      break;
    }

    case "config-changed": {
      configChangedVersion += 1;
      if (nextSnapshot) {
        const genChanged =
          event.payload.storageGeneration !== nextSnapshot.storageGeneration;
        if (genChanged) {
          storageGenerationVersion += 1;
          needsReconcile = true;
        }
        nextSnapshot = {
          ...nextSnapshot,
          configRevision: event.payload.revision,
          storageGeneration: event.payload.storageGeneration,
        };
      }
      break;
    }

    case "diagnostic": {
      if (nextSnapshot) {
        nextSnapshot = {
          ...nextSnapshot,
          captureDiagnostic: event.payload.message || null,
        };
      }
      if (event.payload.message) {
        feedback = makeFeedback("warning", event.payload.message);
      }
      break;
    }
  }

  return {
    ...state,
    snapshot: nextSnapshot,
    lastAppliedSeq: evSeq,
    needsReconcile,
    storageGenerationVersion,
    configChangedVersion,
    lastSealedSegment,
    exportNoticeById,
    feedback,
  };
}

export function coreSyncReducer(
  state: CoreSyncState,
  action: CoreSyncAction
): CoreSyncState {
  switch (action.type) {
    case "SNAPSHOT_LOADED": {
      const snapshotSeq = parseDecimalBigInt(action.snapshot.eventSeq, 0n);
      const prevGen = state.snapshot?.storageGeneration ?? null;
      const genChanged =
        prevGen !== null && prevGen !== action.snapshot.storageGeneration;

      let next: CoreSyncState = {
        ...state,
        loading: false,
        snapshot: action.snapshot,
        lastAppliedSeq: snapshotSeq,
        needsReconcile: false,
        reconcileVersion: state.reconcileVersion + 1,
        storageGenerationVersion: genChanged
          ? state.storageGenerationVersion + 1
          : state.storageGenerationVersion,
      };

      const sortedBuffer = [...action.bufferedEvents].sort((a, b) => {
        const sa = parseDecimalBigInt(a.payload.seq, 0n);
        const sb = parseDecimalBigInt(b.payload.seq, 0n);
        return sa < sb ? -1 : sa > sb ? 1 : 0;
      });

      for (const ev of sortedBuffer) {
        next = applyCoreEventToState(next, ev);
      }
      return next;
    }

    case "CORE_EVENT":
      return applyCoreEventToState(state, action.event);

    case "EXPORTS_LOADED":
      return {
        ...state,
        recentExports: action.items,
      };

    case "SET_PENDING_ACTION":
      return {
        ...state,
        pendingAction: action.action,
      };

    case "SET_FEEDBACK":
      return {
        ...state,
        feedback: action.feedback,
      };

    case "RECONCILE_STARTED":
      return {
        ...state,
        needsReconcile: false,
      };

    case "LOAD_ERROR":
      return {
        ...state,
        loading: false,
        feedback: makeFeedback("error", action.message),
      };
  }
}

export function useIzanagiState() {
  const runtimeAvailable = isTauriRuntime();
  const [state, dispatch] = useReducer(
    coreSyncReducer,
    runtimeAvailable,
    createInitialCoreSyncState
  );

  const snapshotReadyRef = useRef(false);
  const preSnapshotBufferRef = useRef<CoreEventUnion[]>([]);
  const mountedRef = useRef(true);

  const refreshExports = useCallback(async () => {
    if (!runtimeAvailable) return;
    try {
      const items = await listExports(30);
      if (mountedRef.current) {
        dispatch({ type: "EXPORTS_LOADED", items });
      }
    } catch {
      // Silencioso no carregamento secundário; ações explícitas reportam erro.
    }
  }, [runtimeAvailable]);

  const refreshSnapshot = useCallback(async () => {
    if (!runtimeAvailable) return;
    try {
      const snapshot = await getSnapshot();
      if (!mountedRef.current) return;
      const buffered = preSnapshotBufferRef.current;
      preSnapshotBufferRef.current = [];
      snapshotReadyRef.current = true;
      dispatch({ type: "SNAPSHOT_LOADED", snapshot, bufferedEvents: buffered });
    } catch (err) {
      if (mountedRef.current) {
        dispatch({
          type: "LOAD_ERROR",
          message: `Falha ao sincronizar estado com o núcleo: ${String(err)}`,
        });
      }
    }
  }, [runtimeAvailable]);

  useEffect(() => {
    mountedRef.current = true;
    snapshotReadyRef.current = false;
    preSnapshotBufferRef.current = [];

    if (!runtimeAvailable) {
      return () => {
        mountedRef.current = false;
      };
    }

    let cancelled = false;
    let unlisten: (() => void) | null = null;

    (async () => {
      // 1) Assina TODOS os 7 eventos ANTES de chamar `get_snapshot` (Spec §3.2).
      const stopEvents = await subscribeCoreEvents((event) => {
        if (cancelled || !mountedRef.current) return;
        if (!snapshotReadyRef.current) {
          preSnapshotBufferRef.current.push(event);
          return;
        }
        dispatch({ type: "CORE_EVENT", event });
        if (event.kind === "export-progress" || event.kind === "export-finished") {
          void refreshExports();
        }
      });

      if (cancelled) {
        stopEvents();
        return;
      }
      unlisten = stopEvents;

      // 2) Agora consulta snapshot autoritativo e drena apenas eventos mais novos que `eventSeq`.
      await refreshSnapshot();
      await refreshExports();
    })();

    return () => {
      cancelled = true;
      mountedRef.current = false;
      unlisten?.();
      unlisten = null;
    };
  }, [runtimeAvailable, refreshSnapshot, refreshExports]);

  // Reconciliação automática quando ocorre lacuna de sequência ou troca de geração.
  useEffect(() => {
    if (!runtimeAvailable || !state.needsReconcile) return;
    dispatch({ type: "RECONCILE_STARTED" });
    void refreshSnapshot();
    void refreshExports();
  }, [runtimeAvailable, state.needsReconcile, refreshSnapshot, refreshExports]);

  const toggleRecording = useCallback(async () => {
    if (!runtimeAvailable || !state.snapshot) return;
    const nextActive = !state.snapshot.recordingActive;
    dispatch({ type: "SET_PENDING_ACTION", action: "recording" });
    try {
      const res = await setRecording(nextActive);
      dispatch({
        type: "SET_FEEDBACK",
        feedback: makeFeedback(
          res.recordingActive ? "success" : "info",
          res.recordingActive
            ? "Gravação automática ativada."
            : "Captura pausada manualmente e sessão atual encerrada."
        ),
      });
      await refreshSnapshot();
    } catch (err) {
      dispatch({
        type: "SET_FEEDBACK",
        feedback: makeFeedback("error", `Não foi possível alterar captura: ${String(err)}`),
      });
    } finally {
      dispatch({ type: "SET_PENDING_ACTION", action: null });
    }
  }, [runtimeAvailable, state.snapshot, refreshSnapshot]);

  const triggerSaveLast30s = useCallback(async () => {
    if (!runtimeAvailable) return;
    dispatch({ type: "SET_PENDING_ACTION", action: "save_last" });
    try {
      const res = await saveLast(30, false);
      dispatch({
        type: "SET_FEEDBACK",
        feedback: makeFeedback(
          "success",
          `Salvando os últimos ${res.seconds} s.`
        ),
      });
      await refreshExports();
    } catch (err) {
      dispatch({
        type: "SET_FEEDBACK",
        feedback: makeFeedback(
          "error",
          `Salvar últimos 30 s indisponível: ${String(err)}`
        ),
      });
    } finally {
      dispatch({ type: "SET_PENDING_ACTION", action: null });
    }
  }, [runtimeAvailable, refreshExports]);

  const triggerSendToTray = useCallback(async () => {
    if (!runtimeAvailable) return;
    dispatch({ type: "SET_PENDING_ACTION", action: "tray" });
    try {
      await sendToTray();
    } catch (err) {
      dispatch({
        type: "SET_FEEDBACK",
        feedback: makeFeedback(
          "error",
          `Falha ao enviar janela à bandeja: ${String(err)}`
        ),
      });
      dispatch({ type: "SET_PENDING_ACTION", action: null });
    }
  }, [runtimeAvailable]);

  const dismissFeedback = useCallback(() => {
    dispatch({ type: "SET_FEEDBACK", feedback: null });
  }, []);

  const notifyFeedback = useCallback((tone: FeedbackNotice["tone"], message: string) => {
    dispatch({ type: "SET_FEEDBACK", feedback: makeFeedback(tone, message) });
  }, []);

  return {
    state,
    refreshSnapshot,
    refreshExports,
    toggleRecording,
    triggerSaveLast30s,
    triggerSendToTray,
    dismissFeedback,
    notifyFeedback,
  };
}
