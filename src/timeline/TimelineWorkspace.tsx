import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  CheckCircle2,
  Download,
  Film,
  Maximize2,
  Radio,
  Scissors,
  ZoomIn,
  ZoomOut,
} from "lucide-react";
import {
  exportClip,
  getPlaybackManifest,
  listThumbnails,
  queryTimeline,
} from "../bridge/tauri";
import {
  parseDecimalMs,
  translateBreakReasonPtBr,
  type ExportModeName,
  type PlaybackManifestDto,
  type SegmentSealedPayload,
  type SnapshotDto,
  type ThumbnailCursorDto,
  type ThumbnailItemDto,
  type TimelineCursorDto,
  type TimelineSegmentDto,
} from "../bridge/types";
import {
  reconcileAxisWithManifest,
  visualMsToOriginalMs,
  type VisualAxisState,
} from "../player/axis";
import { MsePlayer } from "../player/MsePlayer";
import {
  analyzeSelectionPauses,
  applyTrimInDrag,
  applyTrimOutDrag,
  clamp,
  computeFitZoomMsPerPx,
  computeRulerTicks,
  computeTrimHandleHitboxes,
  createClipAroundPlayhead,
  estimateSelectionBytesLocal,
  formatBytesPtBr,
  formatDurationCompact,
  formatTimelineClock,
  groupTimelineSessions,
  isEditableKeyboardTarget,
  MAX_ZOOM_MS_PER_PX,
  MIN_TRIM_DURATION_MS,
  MIN_TRIM_HANDLE_HIT_PX,
  MIN_ZOOM_MS_PER_PX,
  panViewportMs,
  thumbnailSpans, pendingRecordingMs,
  ThumbnailUiLruCache,
  zoomAroundAnchorPx,
} from "./math";

interface TimelineWorkspaceProps {
  snapshot: SnapshotDto | null;
  runtimeAvailable: boolean;
  reconcileVersion: number;
  storageGenerationVersion: number;
  lastSealedSegment: SegmentSealedPayload | null;
  onExportTriggered: () => void;
  onNotify: (tone: "info" | "success" | "warning" | "error", message: string) => void;
}

interface ClipSelection {
  sessionId: string;
  inVisualMs: number;
  outVisualMs: number;
}

function rgbHex(colorRgb: number): string {
  return `#${(colorRgb & 0xffffff).toString(16).padStart(6, "0")}`;
}

function formatSessionTimestamp(utcMs: number): string {
  if (!utcMs) return "";
  try {
    return new Intl.DateTimeFormat("pt-BR", {
      day: "2-digit",
      month: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
    }).format(new Date(utcMs));
  } catch {
    return "";
  }
}

export function TimelineWorkspace({
  snapshot,
  runtimeAvailable,
  reconcileVersion,
  storageGenerationVersion,
  lastSealedSegment,
  onExportTriggered,
  onNotify,
}: TimelineWorkspaceProps) {
  const [timelineEntries, setTimelineEntries] = useState<TimelineSegmentDto[]>([]);
  const [selectedSessionId, setSelectedSessionId] = useState<string | null>(null);
  const [manifest, setManifest] = useState<PlaybackManifestDto | null>(null);
  const [axis, setAxis] = useState<VisualAxisState | null>(null);
  const [thumbnails, setThumbnails] = useState<ThumbnailItemDto[]>([]);

  const [playheadVisualMs, setPlayheadVisualMs] = useState(0);
  const [seekRequest, setSeekRequest] = useState<{ visualMs: number; nonce: number } | null>(null);
  const [playToggleNonce, setPlayToggleNonce] = useState(0);
  const [isPlaying, setIsPlaying] = useState(false);

  const [selection, setSelection] = useState<ClipSelection | null>(null);
  const [exportMode, setExportMode] = useState<ExportModeName>("mixed");
  const [exporting, setExporting] = useState(false);
  const [lastExportResult, setLastExportResult] = useState<string | null>(null);

  // Viewport da timeline (zoom 10..6000 ms/px + pan horizontal).
  const trackContainerRef = useRef<HTMLDivElement | null>(null);
  const [viewportWidthPx, setViewportWidthPx] = useState(960);
  const [zoom, setMsPerPx] = useState<number | null>(null);
  const [now,setNow] = useState(Date.now);
  const [scrollMs, setScrollMs] = useState(0);
  const [draggingHandle, setDraggingHandle] = useState<"in" | "out" | "playhead" | null>(null);

  const stripRef = useRef<HTMLDivElement>(null);
  const [stripHeight, setStripHeight] = useState(64);
  const thumbLruRef = useRef(new ThumbnailUiLruCache());
  const thumbQueryNonceRef = useRef(0);
  const prevSessionRef = useRef<string | null>(null);
  const atLiveEndRef = useRef(true);

  const sessions = useMemo(() => groupTimelineSessions(timelineEntries), [timelineEntries]);
  const selectedSession = useMemo(
    () => sessions.find((s) => s.sessionId === selectedSessionId) ?? null,
    [sessions, selectedSessionId]
  );

  // Mede largura real do trilho de miniaturas para amostragem 1..64 células e zoom.
  useEffect(() => {
    const el = trackContainerRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    const obs = new ResizeObserver((entries) => {
      const w = entries[0]?.contentRect.width;
      if (w && w > 0) setViewportWidthPx(w);
    });
    obs.observe(el);
    const strip = stripRef.current;
    if (strip) {
      const heights = new ResizeObserver(([entry]) => {
        if (entry.contentRect.height > 0) setStripHeight(entry.contentRect.height);
      });
      heights.observe(strip);
      return () => { obs.disconnect(); heights.disconnect(); };
    }
    return () => obs.disconnect();
  }, [axis?.sessionId, Boolean(axis?.segments.length)]);

  // Consulta e pagina todo o índice da timeline (inclusive períodos fora da 1ª janela UTC).
  const loadFullTimeline = useCallback(async () => {
    if (!runtimeAvailable) return;
    try {
      const all: TimelineSegmentDto[] = [];
      const seen = new Set<string>();
      let cursor: TimelineCursorDto | null = null;
      const toUtcMs = String(Date.now() + 86_400_000);

      for (let pageIdx = 0; pageIdx < 40; pageIdx += 1) {
        const page = await queryTimeline({
          fromUtcMs: "0",
          toUtcMs,
          cursor,
          limit: 250,
        });
        for (const item of page.items) {
          if (!seen.has(item.segmentId)) {
            seen.add(item.segmentId);
            all.push(item);
          }
        }
        if (!page.hasMore || !page.nextCursor) break;
        cursor = page.nextCursor;
      }

      setTimelineEntries(all);
      setSelectedSessionId((prev) => {
        if (prev && all.some((e) => e.sessionId === prev)) return prev;
        const grouped = groupTimelineSessions(all);
        return grouped[0]?.sessionId ?? null;
      });
    } catch (err) {
      onNotify("error", `Falha ao carregar gravações: ${String(err)}`);
    }
  }, [runtimeAvailable, onNotify]);

  const manifestNonce = useRef(0);
  // Carrega manifesto paginado completo da sessão selecionada.
  const loadSessionManifest = useCallback(
    async (sessionId: string) => {
      if (!runtimeAvailable) return;
      try {
        const nonce = ++manifestNonce.current;
        let afterSeq: number | null = null;
        let combined: PlaybackManifestDto | null = null;
        const segById = new Map<string, PlaybackManifestDto["segments"][number]>();

        for (let pageIdx = 0; pageIdx < 40; pageIdx += 1) {
          const page = await getPlaybackManifest({
            sessionId,
            afterSeq,
            limit: 256,
          });
          for (const seg of page.segments) {
            segById.set(seg.segmentId, seg);
          }
          combined = {
            ...page,
            segments: Array.from(segById.values()),
            hasMore: false,
            nextAfterSeq: null,
          };
          if (!page.hasMore || page.nextAfterSeq === null) break;
          afterSeq = page.nextAfterSeq;
        }

        if (combined && nonce === manifestNonce.current) {
          setManifest(combined);
          setAxis((prevAxis) => {
            const rec = reconcileAxisWithManifest(prevAxis, combined!);
            return rec.axis;
          });
        }
      } catch (err) {
        onNotify("error", `Falha ao abrir o vídeo: ${String(err)}`);
      }
    },
    [runtimeAvailable, onNotify]
  );

  // Recarrega índice em boot, reconciliação e mudança de geração do armazenamento.
  useEffect(() => {
    void loadFullTimeline();
  }, [loadFullTimeline, reconcileVersion, storageGenerationVersion]);

  // Limpa seleção/cache ao trocar sessão ou geração do armazenamento.
  useEffect(() => {
    if (!selectedSessionId) {
      ++manifestNonce.current;
      prevSessionRef.current=null;
      setManifest(null);
      setAxis(null);
      setThumbnails([]);
      setSelection(null);
      thumbLruRef.current.clear();
      return;
    }

    if (prevSessionRef.current !== selectedSessionId) {
      prevSessionRef.current = selectedSessionId;
      setMsPerPx(null);
      setScrollMs(0);
      setSeekRequest(null);
      setManifest(null);
      setAxis(null);
      setSelection(null);
      setThumbnails([]);
      thumbLruRef.current.clear();
      atLiveEndRef.current = true;
    }

    void loadSessionManifest(selectedSessionId);
  }, [selectedSessionId, storageGenerationVersion, loadSessionManifest]);

  // Reage a novos segmentos selados: preserva edição ativa; só segue o fim se no fim sem editar.
  useEffect(() => {
    if (!lastSealedSegment || !runtimeAvailable) return;
    void loadFullTimeline();
    if (selectedSessionId && lastSealedSegment.sessionId === selectedSessionId) {
      void loadSessionManifest(selectedSessionId);
    }
  }, [lastSealedSegment, runtimeAvailable, selectedSessionId, loadFullTimeline, loadSessionManifest]);

  const minVisualMs = axis ? Math.round(axis.minVisualTimeSec * 1000) : 0;
  const maxVisualMs = axis ? Math.round(axis.maxVisualTimeSec * 1000) : 0;
  const isSelectedSessionRecording = Boolean(axis && snapshot?.activeSessionState === "recording"
    && snapshot.activeSessionId === axis.sessionId && axis.sessionId === selectedSessionId);
  useEffect(() => {
    if (!isSelectedSessionRecording) return;
    setNow(Date.now());
    const timer = window.setInterval(()=>setNow(Date.now()), 200);
    return ()=>window.clearInterval(timer);
  }, [isSelectedSessionRecording, maxVisualMs]);
  const lastEnd = Number(manifest?.segments.at(-1)?.endUtcMs);
  const pendingMs = pendingRecordingMs(isSelectedSessionRecording, lastEnd, now);
  const totalVisualMs = maxVisualMs + pendingMs;
  const msPerPx = zoom ?? computeFitZoomMsPerPx(totalVisualMs-minVisualMs, viewportWidthPx);
  const visibleDurationMs = Math.max(1, viewportWidthPx * msPerPx);
  const viewStartMs = zoom === null ? minVisualMs : scrollMs;
  const viewEndMs = zoom === null ? totalVisualMs : viewStartMs + visibleDurationMs;
  const sealedViewEnd = Math.min(maxVisualMs, Math.ceil(viewEndMs));

  // Ao carregar nova sessão pela primeira vez, ajusta zoom à sessão e posiciona no fim do último ready.
  useEffect(() => {
    if (!axis || axis.segments.length === 0) return;

    const total = Math.round(axis.maxVisualTimeSec * 1000);
    if (atLiveEndRef.current && !selection && !isPlaying) {
      setPlayheadVisualMs(total);

    } else if (playheadVisualMs < minVisualMs) {
      setPlayheadVisualMs(minVisualMs);
    }

    // Se a seleção expirou completamente pelo FIFO, avisa e limpa seleção inválida.
    if (selection && selection.sessionId === axis.sessionId) {
      if (selection.outVisualMs <= minVisualMs) {
        setSelection(null);
        onNotify(
          "warning",
          "A seleção anterior expirou pelo limite de armazenamento e foi limpa."
        );
      } else if (selection.inVisualMs < minVisualMs) {
        setSelection({
          ...selection,
          inVisualMs: minVisualMs,
        });
      }
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [axis?.sessionId, axis?.maxVisualTicks90k, axis?.minVisualTicks90k]);

  // Pagina todas as miniaturas do intervalo visível, cancelando consultas antigas e respeitando LRU 128/16 MiB.
  useEffect(() => {
    if (!runtimeAvailable || !axis || axis.segments.length === 0) return;

    const queryNonce = ++thumbQueryNonceRef.current;
    const fromOrig = visualMsToOriginalMs(axis, Math.max(minVisualMs, viewStartMs), "in");
    const toOrig = visualMsToOriginalMs(
      axis,
      sealedViewEnd,
      "out"
    );

    if (toOrig <= fromOrig) return;

    const timer = window.setTimeout(() => {
      void (async () => {
        try {
          const collected: ThumbnailItemDto[] = [];
          const seen = new Set<string>();
          let cursor: ThumbnailCursorDto | null = null;

          for (let pageIdx = 0; pageIdx < 24; pageIdx += 1) {
            if (queryNonce !== thumbQueryNonceRef.current) return;
            const page = await listThumbnails({
              sessionId: axis.sessionId,
              fromMs: String(Math.max(0, fromOrig - 5_000)),
              toMs: String(toOrig + 5_000),
              cursor,
              limit: 256,
            });
            for (const item of page.items) {
              if (!seen.has(item.thumbnailId)) {
                seen.add(item.thumbnailId);
                collected.push(item);
              }
            }
            if (!page.hasMore || !page.nextCursor) break;
            cursor = page.nextCursor;
          }

          if (queryNonce !== thumbQueryNonceRef.current) return;
          collected.sort(
            (a, b) => parseDecimalMs(a.timestampMs) - parseDecimalMs(b.timestampMs)
          );
          setThumbnails(collected);
        } catch {
          // Miniaturas tardias ou canceladas não bloqueiam a timeline.
        }
      })();
    }, 60);

    return () => window.clearTimeout(timer);
  }, [runtimeAvailable, axis, minVisualMs, maxVisualMs, viewStartMs, sealedViewEnd]);

  const sampledCells = useMemo(() => {
    if (!axis || !axis.segments.length) return [];
    return thumbnailSpans(axis, thumbnails, viewStartMs, sealedViewEnd, msPerPx, stripHeight);
  }, [axis, thumbnails, viewStartMs, sealedViewEnd, msPerPx, stripHeight]);

  const fallbackThumbUrl = useMemo(() => {
    const firstWithThumb = sampledCells.find((c) => c.resolvedUrl);
    return firstWithThumb?.resolvedUrl ?? null;
  }, [sampledCells]);

  const rulerTicks = useMemo(
    () => computeRulerTicks(viewStartMs, viewEndMs, viewportWidthPx),
    [viewStartMs, viewEndMs, viewportWidthPx]
  );

  const requestSeek = useCallback(
    (targetVisualMs: number) => {
      const clamped = clamp(Math.round(targetVisualMs), minVisualMs, maxVisualMs);
      atLiveEndRef.current = clamped >= maxVisualMs - 250;
      setPlayheadVisualMs(clamped);
      setSeekRequest((prev) => ({ visualMs: clamped, nonce: (prev?.nonce ?? 0) + 1 }));
    },
    [minVisualMs, maxVisualMs]
  );

  // Atalhos de teclado da timeline: Espaço, C, [, ] (desabilitados em inputs/controles).
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.altKey || e.metaKey) return;
      if (isEditableKeyboardTarget(e.target)) return;
      if (!axis || axis.segments.length === 0) return;

      if (e.code === "Space") {
        e.preventDefault();
        setPlayToggleNonce((n) => n + 1);
      } else if (e.key === "c" || e.key === "C") {
        e.preventDefault();
        const [inMs, outMs] = createClipAroundPlayhead(
          playheadVisualMs,
          minVisualMs,
          maxVisualMs
        );
        atLiveEndRef.current = false;
        setSelection({ sessionId: axis.sessionId, inVisualMs: inMs, outVisualMs: outMs });
      } else if (e.key === "[") {
        e.preventDefault();
        atLiveEndRef.current = false;
        setSelection((prev) => {
          const curOut =
            prev && prev.sessionId === axis.sessionId
              ? prev.outVisualMs
              : Math.min(maxVisualMs, playheadVisualMs + 30_000);
          const [nextIn, nextOut] = applyTrimInDrag(
            playheadVisualMs,
            curOut,
            minVisualMs,
            maxVisualMs
          );
          return { sessionId: axis.sessionId, inVisualMs: nextIn, outVisualMs: nextOut };
        });
      } else if (e.key === "]") {
        e.preventDefault();
        atLiveEndRef.current = false;
        setSelection((prev) => {
          const curIn =
            prev && prev.sessionId === axis.sessionId
              ? prev.inVisualMs
              : Math.max(minVisualMs, playheadVisualMs - 30_000);
          const [nextIn, nextOut] = applyTrimOutDrag(
            curIn,
            playheadVisualMs,
            minVisualMs,
            maxVisualMs
          );
          return { sessionId: axis.sessionId, inVisualMs: nextIn, outVisualMs: nextOut };
        });
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [axis, playheadVisualMs, minVisualMs, maxVisualMs]);

  const visualMsToPx = useCallback(
    (ms: number) => (ms - viewStartMs) / msPerPx,
    [viewStartMs, msPerPx]
  );

  const clientXToVisualMs = useCallback(
    (clientX: number) => {
      const rect = trackContainerRef.current?.getBoundingClientRect();
      if (!rect) return playheadVisualMs;
      const relX = clamp(clientX - rect.left, 0, rect.width);
      return clamp(Math.round(viewStartMs + relX * msPerPx), minVisualMs, maxVisualMs);
    },
    [viewStartMs, msPerPx, minVisualMs, maxVisualMs, playheadVisualMs]
  );

  // Roda = zoom ancorado no cursor; Shift + Roda = pan horizontal.
  const handleWheel = useCallback(
    (e: React.WheelEvent<HTMLDivElement>) => {
      if (!axis || totalVisualMs <= 0) return;
      e.preventDefault();
      if (e.shiftKey || Math.abs(e.deltaX) > Math.abs(e.deltaY)) {
        const delta = e.deltaX !== 0 ? e.deltaX : e.deltaY;
        setScrollMs((prev) =>
          panViewportMs(prev, delta * msPerPx * 0.65, totalVisualMs, viewportWidthPx, msPerPx)
        );
        return;
      }

      const rect = trackContainerRef.current?.getBoundingClientRect();
      const anchorPx = rect ? clamp(e.clientX - rect.left, 0, rect.width) : viewportWidthPx / 2;
      if (msPerPx < MIN_ZOOM_MS_PER_PX) return;
      const factor = e.deltaY < 0 ? 0.8 : 1.25;
      const next = zoomAroundAnchorPx(
        msPerPx,
        viewStartMs,
        totalVisualMs,
        viewportWidthPx,
        anchorPx,
        factor
      );
      setMsPerPx(next.msPerPx);
      setScrollMs(next.scrollMs);
    },
    [axis, totalVisualMs, msPerPx, viewStartMs, viewportWidthPx]
  );

  // Arraste com Pointer Capture para playhead e alças In/Out.
  const handleTrackPointerDown = useCallback(
    (e: React.PointerEvent<HTMLDivElement>) => {
      if (!axis || axis.segments.length === 0) return;
      const x = e.clientX - e.currentTarget.getBoundingClientRect().left;
      if (x > visualMsToPx(maxVisualMs) || x < visualMsToPx(minVisualMs)) return;
      const targetMs = clientXToVisualMs(e.clientX);
      e.currentTarget.setPointerCapture(e.pointerId);
      setDraggingHandle("playhead");
      requestSeek(targetMs);
    },
    [axis, clientXToVisualMs, requestSeek, visualMsToPx, maxVisualMs, minVisualMs]
  );

  const handleHandlePointerDown = useCallback(
    (which: "in" | "out") => (e: React.PointerEvent<HTMLDivElement>) => {
      e.stopPropagation();
      e.currentTarget.setPointerCapture(e.pointerId);
      atLiveEndRef.current = false;
      setDraggingHandle(which);
    },
    []
  );

  const handlePointerMove = useCallback(
    (e: React.PointerEvent<HTMLDivElement>) => {
      if (!draggingHandle || !axis) return;
      const targetMs = clientXToVisualMs(e.clientX);

      if (draggingHandle === "playhead") {
        requestSeek(targetMs);
      } else if (draggingHandle === "in" && selection) {
        const [nextIn, nextOut] = applyTrimInDrag(
          targetMs,
          selection.outVisualMs,
          minVisualMs,
          maxVisualMs
        );
        setSelection({ ...selection, inVisualMs: nextIn, outVisualMs: nextOut });
      } else if (draggingHandle === "out" && selection) {
        const [nextIn, nextOut] = applyTrimOutDrag(
          selection.inVisualMs,
          targetMs,
          minVisualMs,
          maxVisualMs
        );
        setSelection({ ...selection, inVisualMs: nextIn, outVisualMs: nextOut });
      }
    },
    [draggingHandle, axis, clientXToVisualMs, requestSeek, selection, minVisualMs, maxVisualMs]
  );

  const handlePointerUp = useCallback((e: React.PointerEvent<HTMLDivElement>) => {
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
    setDraggingHandle(null);
  }, []);

  // Conversão exata visual -> original para seleção e análise de exportação.
  const selectionOriginalRange = useMemo(() => {
    if (!selection || !axis || selection.sessionId !== axis.sessionId) return null;
    const inOrigMs = visualMsToOriginalMs(axis, selection.inVisualMs, "in");
    const outOrigMs = visualMsToOriginalMs(axis, selection.outVisualMs, "out");
    return {
      inOrigMs,
      outOrigMs,
      visualDurationMs: Math.max(0, selection.outVisualMs - selection.inVisualMs),
    };
  }, [selection, axis]);

  const localEstimateBytes = useMemo(() => {
    if (!selectionOriginalRange || !axis) return null;
    return estimateSelectionBytesLocal(
      axis.segments,
      null,
      selectionOriginalRange.inOrigMs,
      selectionOriginalRange.outOrigMs
    );
  }, [selectionOriginalRange, axis]);

  const pauseAnalysis = useMemo(() => {
    if (!selectionOriginalRange || !axis) return null;
    return analyzeSelectionPauses(
      timelineEntries,
      axis.sessionId,
      selectionOriginalRange.inOrigMs,
      selectionOriginalRange.outOrigMs
    );
  }, [selectionOriginalRange, axis, timelineEntries]);

  const selectionTooShort =
    selectionOriginalRange !== null &&
    selectionOriginalRange.visualDurationMs < MIN_TRIM_DURATION_MS;

  const canExport =
    runtimeAvailable &&
    !exporting &&
    Boolean(axis && selectedSession && selectionOriginalRange && !selectionTooShort);

  const handleExportOneClick = useCallback(async () => {
    if (!axis || !selectedSession || !selectionOriginalRange || selectionTooShort) return;
    setExporting(true);
    setLastExportResult(null);
    try {
      const strategy = pauseAnalysis?.recommendedStrategy ?? "compact";
      const res = await exportClip({
        sessionId: axis.sessionId,
        gameName: selectedSession.gameDisplayName,
        inMs: String(selectionOriginalRange.inOrigMs),
        outMs: String(selectionOriginalRange.outOrigMs),
        mode: exportMode,
        strategy,
        planOnly: false,
      });

      const effIn = parseDecimalMs(res.actualInMs);
      const effOut = parseDecimalMs(res.actualOutMs);
      const effBytes = Number(res.estimatedOutputBytes);
      const detail = `Exportação #${res.exportId} enviada (${formatTimelineClock(effIn)} → ${formatTimelineClock(effOut)}, ${effBytes > 0 ? formatBytesPtBr(effBytes) : "em cálculo"}).`;
      setLastExportResult(detail);
      onNotify("success", detail);
      onExportTriggered();
    } catch (err) {
      onNotify("error", `Falha ao exportar clipe: ${String(err)}`);
    } finally {
      setExporting(false);
    }
  }, [
    axis,
    selectedSession,
    selectionOriginalRange,
    selectionTooShort,
    pauseAnalysis,
    exportMode,
    onNotify,
    onExportTriggered,
  ]);



  const maxScrollMs = zoom === null ? 0 : Math.max(0, totalVisualMs - visibleDurationMs);
  const handleHitboxes = useMemo(() => {
    if (!selection || !axis || selection.sessionId !== axis.sessionId) return null;
    const inPx = visualMsToPx(selection.inVisualMs);
    const outPx = visualMsToPx(selection.outVisualMs);
    return {
      inPx,
      outPx,
      hitboxes: computeTrimHandleHitboxes(inPx, outPx, MIN_TRIM_HANDLE_HIT_PX),
    };
  }, [selection, axis, visualMsToPx]);

  return (
    <main className="flex flex-1 min-h-0 flex-col gap-1 overflow-hidden px-2 pb-2">
      {/* Player MSE 16:9 */}
      <MsePlayer
        key={selectedSessionId ?? "empty"}
        manifest={manifest?.sessionId===selectedSessionId ? manifest : null}
        axis={axis}
        playheadVisualMs={playheadVisualMs}
        seekRequest={seekRequest}
        selectionInVisualMs={selection ? selection.inVisualMs : null}
        fallbackThumbnailUrl={fallbackThumbUrl}
        onPlayheadChange={(ms) => {
          setPlayheadVisualMs(ms);
          atLiveEndRef.current = ms >= maxVisualMs - 250;
        }}
        onPlayingChange={setIsPlaying}
        onAxisUpdated={(nextAxis) => setAxis(nextAxis)}
        onManifestStale={() => {
          if (selectedSessionId) {
            void loadSessionManifest(selectedSessionId);
          }
        }}
        playToggleNonce={playToggleNonce}
      />

      {/* Painel estilo Steam: seletor de sessão, régua, miniaturas, alças e exportação 1-clique */}
      <section className="flex shrink-0 flex-col gap-2 rounded-md border border-border-subtle bg-bg-surface p-2">
        {/* Linha 1: Seletor de sessão + controles de zoom e atalhos */}
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex flex-wrap items-center gap-2.5 min-w-0">
            <label htmlFor="session-selector" className="text-xs font-medium text-text-secondary">
              Sessão
            </label>
            <select
              id="session-selector"
              value={selectedSessionId ?? ""}
              onChange={(e) => setSelectedSessionId(e.target.value || null)}
              disabled={sessions.length === 0}
              className="max-w-sm rounded border border-border-subtle bg-bg-elevated px-2.5 py-1.5 text-xs font-medium text-text-primary disabled:opacity-50"
            >
              {sessions.length === 0 ? (
                <option value="">Nenhuma sessão gravada no índice</option>
              ) : (
                sessions.map((s) => (
                  <option key={s.sessionId} value={s.sessionId}>
                    {s.gameDisplayName} · {formatSessionTimestamp(s.startedUtcMs)} (
                    {formatDurationCompact(s.totalRecordedMs)})
                    {s.sessionState === "recording" ? " · AO VIVO" : ""}
                  </option>
                ))
              )}
            </select>

            {selectedSession && (
              <span className="flex items-center gap-1.5 text-[11px] text-text-secondary">
                <span
                  className="inline-block h-2.5 w-2.5 rounded-sm"
                  style={{ backgroundColor: rgbHex(selectedSession.gameColorRgb) }}
                  aria-hidden="true"
                />
                <span className="font-mono tabular-nums">
                  {selectedSession.width}×{selectedSession.height}
                </span>
                <span>·</span>
                <span className="tabular-nums">{formatDurationCompact(selectedSession.totalRecordedMs)}</span>
                {isSelectedSessionRecording && (
                  <span className="ml-1 inline-flex items-center gap-1 text-recording font-medium">
                    <Radio className="h-3 w-3" aria-hidden="true" />
                    Gravando agora
                  </span>
                )}
              </span>
            )}
          </div>

          <div className="flex items-center gap-1.5">
            <button
              type="button"
              onClick={() => {
                if (!axis) return;
                const [inMs, outMs] = createClipAroundPlayhead(
                  playheadVisualMs,
                  minVisualMs,
                  maxVisualMs
                );
                atLiveEndRef.current = false;
                setSelection({ sessionId: axis.sessionId, inVisualMs: inMs, outVisualMs: outMs });
              }}
              disabled={!axis || axis.segments.length === 0}
              title="Selecionar 30 s centrados no playhead (C)"
              className="flex items-center gap-1.5 rounded border border-border-subtle bg-bg-elevated px-2.5 py-1 text-xs font-medium text-text-primary hover:border-accent/60 disabled:opacity-40"
            >
              <Scissors className="h-3.5 w-3.5" aria-hidden="true" />
              <span>Selecionar clipe (C)</span>
            </button>

            <button
              type="button"
              onClick={() => {
                const next = zoomAroundAnchorPx(
                  msPerPx,
                  viewStartMs,
                  totalVisualMs,
                  viewportWidthPx,
                  viewportWidthPx / 2,
                  1.35
                );
                setMsPerPx(next.msPerPx);
                setScrollMs(next.scrollMs);
              }}
              disabled={!axis || msPerPx >= MAX_ZOOM_MS_PER_PX}
              aria-label="Diminuir zoom da timeline"
              title="Afastar zoom"
              className="rounded border border-border-subtle bg-bg-elevated p-1.5 text-text-secondary hover:text-text-primary disabled:opacity-40"
            >
              <ZoomOut className="h-3.5 w-3.5" aria-hidden="true" />
            </button>

            <button
              type="button"
              onClick={() => {
                const next = zoomAroundAnchorPx(
                  msPerPx,
                  viewStartMs,
                  totalVisualMs,
                  viewportWidthPx,
                  viewportWidthPx / 2,
                  0.74
                );
                setMsPerPx(next.msPerPx);
                setScrollMs(next.scrollMs);
              }}
              disabled={!axis || msPerPx <= MIN_ZOOM_MS_PER_PX}
              aria-label="Aumentar zoom da timeline"
              title="Aproximar zoom"
              className="rounded border border-border-subtle bg-bg-elevated p-1.5 text-text-secondary hover:text-text-primary disabled:opacity-40"
            >
              <ZoomIn className="h-3.5 w-3.5" aria-hidden="true" />
            </button>

            <button
              type="button"
              onClick={() => {
                if (!axis) return;
                setMsPerPx(null);
                setScrollMs(0);
              }}
              disabled={!axis || axis.segments.length === 0}
              aria-label="Ajustar zoom à sessão inteira"
              title="Ajustar à sessão"
              className="flex items-center gap-1 rounded border border-border-subtle bg-bg-elevated px-2 py-1 text-xs text-text-secondary hover:text-text-primary disabled:opacity-40"
            >
              <Maximize2 className="h-3.5 w-3.5" aria-hidden="true" />
              <span>Ajustar</span>
            </button>
          </div>
        </div>

        {/* Linha 2: Trilho visual (régua MM:SS + miniaturas <img> + pausas || + alças In/Out + playhead) */}
        {!axis || axis.segments.length === 0 ? (
          <div className="flex flex-col items-center justify-center rounded border border-dashed border-border-subtle bg-bg-base/70 py-8 text-center">
            <Film className="mb-2 h-6 w-6 text-text-secondary/70" aria-hidden="true" />
            <p className="text-xs font-medium text-text-primary">
              Aguardando a primeira gravação
            </p>
            <p className="mt-0.5 max-w-md text-[11px] text-text-secondary">
              Ative a captura na barra superior e abra um jogo.
            </p>
          </div>
        ) : (
          <div className="flex flex-col gap-1.5">
            <div ref={trackContainerRef} className="relative overflow-hidden pb-3 pt-1 touch-none cursor-crosshair"
              onWheel={handleWheel} onPointerDown={handleTrackPointerDown} onPointerMove={handlePointerMove}
              onPointerCancel={handlePointerUp} onPointerUp={handlePointerUp}>
            {/* Régua cumulativa MM:SS */}
            <div className="relative h-5 select-none overflow-hidden border-b border-border-subtle/80 text-[10px] font-mono tabular-nums text-text-secondary">
              {rulerTicks.map((tick) => {
                const leftPx = visualMsToPx(tick.visualMs);
                if (leftPx < -30 || leftPx > viewportWidthPx + 30) return null;
                return (
                  <div
                    key={tick.visualMs}
                    className="absolute top-0 flex flex-col items-start"
                    style={{ left: `${leftPx}px` }}
                  >
                    <span className="pl-1">{tick.label}</span>
                    <span className="h-1.5 w-px bg-border-subtle" />
                  </div>
                );
              })}
            </div>

            {/* Faixa interativa de miniaturas, pausas, seleção e playhead */}
            <div
              ref={stripRef}
              role="region"
              aria-label="Linha do tempo de gravação"
              className="relative mt-1 h-16 select-none bg-bg-base"
            >
              <div className="absolute inset-y-0 left-0 overflow-hidden pointer-events-none"
                style={{ width: clamp(visualMsToPx(maxVisualMs), 0, viewportWidthPx) }}>
                {sampledCells.map(cell => (
                  <StripImage key={cell.left} item={cell.thumbnail} url={cell.resolvedUrl}
                    cache={thumbLruRef.current} left={visualMsToPx(cell.left)} width={cell.widthPx} />
                ))}
              </div>

              {/* Faixa expirada pelo FIFO (se minVisualMs > viewStartMs) */}
              {minVisualMs > viewStartMs && (
                <div
                  className="pointer-events-none absolute inset-y-0 left-0 border-r border-amber-500/50 bg-bg-base/80"
                  style={{ width: `${clamp(visualMsToPx(minVisualMs), 0, viewportWidthPx)}px` }}
                  title="Trecho anterior expirado pelo limite de armazenamento"
                />
              )}

              {/* Região em gravação (cauda aberta indisponível para seleção) */}
              {pendingMs > 0 && maxVisualMs < viewEndMs && (
                <div
                  className="absolute inset-y-0 z-40 cursor-not-allowed flex items-center justify-center border-l border-recording/60 bg-recording/10 text-[10px] font-medium text-red-200"
                  style={{
                    left: visualMsToPx(maxVisualMs), width: pendingMs/msPerPx,
                    backgroundImage: "repeating-linear-gradient(135deg, transparent 0 5px, rgb(248 113 113 / 30%) 5px 8px)",
                  }}
                  onPointerDown={event=>event.stopPropagation()}
                  title="Gravando agora. Aguarde para selecionar."
                >
                  <span className="truncate px-2">Em gravação</span>
                </div>
              )}

              {/* Marcadores de pausa comprimida `||` com duração real e motivo */}
              {axis.pauses.map((pause) => {
                const px = visualMsToPx(pause.visualMs);
                if (px < -12 || px > viewportWidthPx + 12) return null;
                return (
                  <div
                    key={`${pause.prevRunNo}-${pause.nextRunNo}`}
                    className="absolute inset-y-0 z-10 flex w-4 -translate-x-1/2 items-center justify-center bg-bg-base/85 border-x border-amber-400/70 text-[10px] font-bold text-amber-300"
                    style={{ left: `${px}px` }}
                    title={`Pausa de ${formatDurationCompact(pause.realPauseMs)} · ${translateBreakReasonPtBr(pause.breakReason)}`}
                  >
                    ||
                  </div>
                );
              })}

              {/* Overlay da seleção + alças arrastáveis In/Out com hitbox >= 16 px sem sobreposição */}
              {handleHitboxes && (
                <>
                  <div
                    className="pointer-events-none absolute -inset-y-1 z-10 border-[3px] border-blue-400 bg-blue-500/30"
                    style={{
                      left: `${clamp(handleHitboxes.inPx, 0, viewportWidthPx)}px`,
                      width: `${Math.max(
                        2,
                        clamp(handleHitboxes.outPx, 0, viewportWidthPx) -
                          clamp(handleHitboxes.inPx, 0, viewportWidthPx)
                      )}px`,
                    }}
                  />

                  {/* Alça In (`[`) */}
                  <div
                    role="slider"
                    tabIndex={0}
                    aria-label="Início do clipe"
                    aria-valuemin={minVisualMs}
                    aria-valuemax={selection!.outVisualMs}
                    aria-valuenow={selection!.inVisualMs}
                    onPointerDown={handleHandlePointerDown("in")}
                    style={{
                      left: `${handleHitboxes.hitboxes[0][0]}px`,
                      width: `${Math.max(
                        MIN_TRIM_HANDLE_HIT_PX,
                        handleHitboxes.hitboxes[0][1] - handleHitboxes.hitboxes[0][0]
                      )}px`,
                    }}
                    className="absolute -inset-y-1 z-20 flex cursor-ew-resize items-center justify-center group"
                    title="Arrastar início do clipe (atalho [)"
                  >
                    <div className="h-full w-2.5 rounded-l bg-accent group-hover:bg-accent-hover" />
                  </div>

                  {/* Alça Out (`]`) */}
                  <div
                    role="slider"
                    tabIndex={0}
                    aria-label="Fim do clipe"
                    aria-valuemin={selection!.inVisualMs}
                    aria-valuemax={maxVisualMs}
                    aria-valuenow={selection!.outVisualMs}
                    onPointerDown={handleHandlePointerDown("out")}
                    style={{
                      left: `${handleHitboxes.hitboxes[1][0]}px`,
                      width: `${Math.max(
                        MIN_TRIM_HANDLE_HIT_PX,
                        handleHitboxes.hitboxes[1][1] - handleHitboxes.hitboxes[1][0]
                      )}px`,
                    }}
                    className="absolute -inset-y-1 z-20 flex cursor-ew-resize items-center justify-center group"
                    title="Arrastar fim do clipe (atalho ])"
                  >
                    <div className="h-full w-2.5 rounded-r bg-accent group-hover:bg-accent-hover" />
                  </div>
                </>
              )}

              {/* Playhead branco (Spec §6.1) */}
              <div
                className="pointer-events-none absolute -top-6 -bottom-2 z-30 w-0.5 -translate-x-1/2 bg-white shadow-[0_0_6px_rgba(255,255,255,0.65)]"
                style={{ left: `${visualMsToPx(playheadVisualMs)}px` }}
              >
                <div className="h-3.5 w-3 -translate-x-[5px] rounded-t-sm rounded-b-full bg-white" />
              </div>
            </div>

            {/* Barra de pan horizontal */}
            </div>
            {maxScrollMs > 0 && (
              <div className="flex items-center gap-2 text-[11px] text-text-secondary">
                <span>Pan</span>
                <input
                  type="range"
                  min={0}
                  max={Math.round(maxScrollMs)}
                  value={Math.round(clamp(scrollMs, 0, maxScrollMs))}
                  onChange={(e) => setScrollMs(Number(e.target.value))}
                  aria-label="Deslocamento horizontal da timeline"
                  className="h-1.5 flex-1 cursor-pointer accent-accent"
                />

              </div>
            )}
          </div>
        )}

        {/* Linha 3: Resumo da seleção, estimativa local instantânea, modo e Exportar Clipe (1 clique) */}
        <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border-subtle pt-3">
          <div className="flex flex-col gap-1 text-xs">
            {selection && selectionOriginalRange ? (
              <>
                <div className="flex flex-wrap items-center gap-2">
                  <span className="font-mono tabular-nums font-medium text-text-primary">
                    Corte: {formatTimelineClock(selection.inVisualMs, false)} →{" "}
                    {formatTimelineClock(selection.outVisualMs, false)} (
                    {formatDurationCompact(selectionOriginalRange.visualDurationMs)})
                  </span>
                  {localEstimateBytes !== null && (
                    <span
                      className="font-mono tabular-nums text-text-secondary"
                      title="Estimativa instantânea a partir dos segmentos gravados (4 faixas de áudio)"
                    >
                      · ~{formatBytesPtBr(localEstimateBytes)} (aprox. origem)
                    </span>
                  )}
                </div>

                {selectionTooShort ? (
                  <p className="text-[11px] text-recording">
                    Arraste as alças para selecionar pelo menos meio segundo.
                  </p>
                ) : (
                  <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-[11px] text-text-secondary">
                    {pauseAnalysis && pauseAnalysis.predictedIdrOffsetMs >= 100 && (
                      <span>
                        O clipe pode começar antes em até{" "}
                        {(pauseAnalysis.predictedIdrOffsetMs / 1000).toFixed(1).replace(".", ",")} s
                      </span>
                    )}
                    {pauseAnalysis && pauseAnalysis.deliberatePauseCount > 0 && (
                      <span>
                        Tempo de pausa removido (
                        {formatDurationCompact(pauseAnalysis.compactedPauseMs)})
                      </span>
                    )}
                    {pauseAnalysis && pauseAnalysis.requiresSplitFallback && (
                      <span className="text-amber-200">
                        A gravação foi interrompida. O clipe será salvo em partes.
                      </span>
                    )}
                    {lastExportResult && (
                      <span className="inline-flex items-center gap-1 text-success">
                        <CheckCircle2 className="h-3.5 w-3.5" aria-hidden="true" />
                        {lastExportResult}
                      </span>
                    )}
                  </div>
                )}
              </>
            ) : (
              <div className="text-xs text-text-secondary">
                Pressione <kbd className="rounded border border-border-subtle bg-bg-elevated px-1.5 py-0.5 font-mono text-[10px] text-text-primary">C</kbd>{" "}
                para selecionar 30 s na posição atual, ou use{" "}
                <kbd className="rounded border border-border-subtle bg-bg-elevated px-1.5 py-0.5 font-mono text-[10px] text-text-primary">[</kbd>{" "}
                e{" "}
                <kbd className="rounded border border-border-subtle bg-bg-elevated px-1.5 py-0.5 font-mono text-[10px] text-text-primary">]</kbd>{" "}
                para marcar início e fim.
              </div>
            )}
          </div>

          <div className="flex flex-wrap items-center gap-2">
            {/* Alternador Mixado (padrão) vs Para Edição */}
            <div
              role="group"
              aria-label="Modo de exportação"
              className="flex items-center rounded border border-border-subtle bg-bg-base p-0.5 text-xs"
            >
              <button
                type="button"
                onClick={() => setExportMode("mixed")}
                aria-pressed={exportMode === "mixed"}
                className={`rounded px-2.5 py-1 font-medium transition-colors ${
                  exportMode === "mixed"
                    ? "bg-bg-elevated text-text-primary"
                    : "text-text-secondary hover:text-text-primary"
                }`}
              >
                Som combinado
              </button>
              <button
                type="button"
                onClick={() => setExportMode("editing")}
                aria-pressed={exportMode === "editing"}
                className={`rounded px-2.5 py-1 font-medium transition-colors ${
                  exportMode === "editing"
                    ? "bg-bg-elevated text-text-primary"
                    : "text-text-secondary hover:text-text-primary"
                }`}
              >
                Para Edição
              </button>
            </div>

            {/* Exportar Clipe em um único clique (sem modal de confirmação) */}
            <button
              type="button"
              onClick={() => void handleExportOneClick()}
              disabled={!canExport}
              title={
                selectionTooShort
                  ? "Intervalo menor que 500 ms"
                  : "Exportar imediatamente no modo selecionado sem recodificar"
              }
              className="flex items-center gap-1.5 rounded-md border border-accent/60 bg-accent px-3.5 py-1.5 text-xs font-semibold text-text-primary transition-colors hover:bg-accent-hover disabled:cursor-not-allowed disabled:opacity-45 whitespace-nowrap"
            >
              <Download className="h-3.5 w-3.5" aria-hidden="true" />
              <span>{exporting ? "Exportando..." : "Exportar Clipe"}</span>
            </button>
          </div>
        </div>
      </section>
    </main>
  );
}

function StripImage({ item, url, cache, left, width }: {
  item: ThumbnailItemDto; url: string; cache: ThumbnailUiLruCache; left: number; width: number;
}) {
  const ref = useRef<HTMLImageElement>(null);
  const { thumbnailId, width: w, height: h } = item;
  useEffect(() => {
    let cancelled = false;
    let src: string | undefined;
    const img = ref.current;
    cache.load(item, url).then(blob => {
      if (img && !cancelled) {
        src = URL.createObjectURL(blob);
        img.src = src;
      }
    }).catch(() => { /* O FIFO pode remover um quadro entre a consulta e a leitura. */ });
    return () => {
      cancelled = true;
      img?.removeAttribute("src");
      if (src) URL.revokeObjectURL(src);
    };
  }, [cache, url, thumbnailId, w, h]);
  return <img ref={ref} alt="" draggable={false}
    className="absolute inset-y-0 h-full max-w-none object-cover opacity-85" style={{ left, width }} />;
}
