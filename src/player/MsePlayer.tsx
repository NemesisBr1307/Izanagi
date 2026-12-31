import { useLayoutEffect, useCallback, useEffect, useRef, useState } from "react";
import {
  AlertTriangle,
  Pause,
  Play,
  RotateCcw,
  SkipBack,
  SkipForward,
  Volume2,
  VolumeX,
} from "lucide-react";
import type { PlaybackManifestDto } from "../bridge/types";
import { formatTimelineClock } from "../timeline/math";
import type { VisualAxisState } from "./axis";
import {
  createBrowserMseEnv,
  DualBufferMseController,
  type PlayerStatusSnapshot,
  type VideoElementLike,
} from "./queue";

interface MsePlayerProps {
  manifest: PlaybackManifestDto | null;
  axis: VisualAxisState | null;
  playheadVisualMs: number;
  seekRequest: { visualMs: number; nonce: number } | null;
  selectionInVisualMs: number | null;
  fallbackThumbnailUrl: string | null;
  onPlayheadChange: (visualMs: number) => void;
  onPlayingChange: (playing: boolean) => void;
  onAxisUpdated: (axis: VisualAxisState) => void;
  onManifestStale: () => void;
  playToggleNonce: number;
}

export function MsePlayer({
  manifest,
  axis,
  playheadVisualMs,
  seekRequest,
  selectionInVisualMs,
  fallbackThumbnailUrl,
  onPlayheadChange,
  onPlayingChange,
  onAxisUpdated,
  onManifestStale,
  playToggleNonce,
}: MsePlayerProps) {
  const videoRef = useRef<HTMLVideoElement | null>(null);
  const controllerRef = useRef<DualBufferMseController | null>(null);

  const [isPlaying, setIsPlaying] = useState(false);
  const [muted, setMuted] = useState(false);
  const [volume, setVolume] = useState(0.85);
  const [status, setStatus] = useState<PlayerStatusSnapshot>({
    phase: "idle",
    notice: null,
    errorReason: null,
    mediaSourceGeneration: 0,
    inFlightRequests: 0,
    pendingBytes: 0,
    minVisualTimeSec: 0,
    maxVisualTimeSec: 0,
    mixAbsentSegmentCount: 0,
  });

  const onPlayheadChangeRef = useRef(onPlayheadChange);
  const onPlayingChangeRef = useRef(onPlayingChange);
  const onAxisUpdatedRef = useRef(onAxisUpdated);
  const onManifestStaleRef = useRef(onManifestStale);
  onPlayheadChangeRef.current = onPlayheadChange;
  onPlayingChangeRef.current = onPlayingChange;
  onAxisUpdatedRef.current = onAxisUpdated;
  onManifestStaleRef.current = onManifestStale;

  // Inicializa controlador MSE com limpeza 100% idempotente sob React 19 StrictMode.
  useLayoutEffect(() => {
    const videoEl = videoRef.current;
    if (!videoEl) return;

    const controller = new DualBufferMseController(
      videoEl as unknown as VideoElementLike,
      createBrowserMseEnv(),
      {
        onStatusChange: (next) => setStatus(next),
        onAxisUpdated: (nextAxis) => onAxisUpdatedRef.current(nextAxis),
        onManifestStale: () => onManifestStaleRef.current(),
      }
    );
    controllerRef.current = controller;

    let rvfcId: number | null = null;
    const videoWithRvfc = videoEl as HTMLVideoElement & {
      requestVideoFrameCallback?: (cb: () => void) => number;
      cancelVideoFrameCallback?: (handle: number) => void;
    };

    const scheduleFrame = () => {
      if (!videoWithRvfc.requestVideoFrameCallback) return;
      rvfcId = videoWithRvfc.requestVideoFrameCallback(() => {
        if (controller.isSeeking() || videoEl.seeking) {
          if (!videoEl.paused) scheduleFrame();
          return;
        }
        const ms = Math.round(videoEl.currentTime * 1000);
        onPlayheadChangeRef.current(ms);
        controller.onPlaybackProgress(videoEl.currentTime);
        if (!videoEl.paused) {
          scheduleFrame();
        }
      });
    };

    const handleTimeUpdate = () => {
      if (controller.isSeeking() || videoEl.seeking) return;
      const ms = Math.round(videoEl.currentTime * 1000);
      onPlayheadChangeRef.current(ms);
      controller.onPlaybackProgress(videoEl.currentTime);
    };

    const handlePlay = () => {
      setIsPlaying(true);
      onPlayingChangeRef.current(true);
      scheduleFrame();
    };

    const handlePause = () => {
      setIsPlaying(false);
      onPlayingChangeRef.current(false);
      if (rvfcId !== null && videoWithRvfc.cancelVideoFrameCallback) {
        videoWithRvfc.cancelVideoFrameCallback(rvfcId);
        rvfcId = null;
      }
    };

    videoEl.addEventListener("timeupdate", handleTimeUpdate);
    videoEl.addEventListener("play", handlePlay);
    videoEl.addEventListener("pause", handlePause);
    videoEl.addEventListener("ended", handlePause);

    return () => {
      if (rvfcId !== null && videoWithRvfc.cancelVideoFrameCallback) {
        videoWithRvfc.cancelVideoFrameCallback(rvfcId);
      }
      videoEl.removeEventListener("timeupdate", handleTimeUpdate);
      videoEl.removeEventListener("play", handlePlay);
      videoEl.removeEventListener("pause", handlePause);
      videoEl.removeEventListener("ended", handlePause);
      controller.dispose();
      controllerRef.current = null;
    };
  }, []);

  // Sincroniza volume/mute locais do player (independentes do mixer de gravação).
  useEffect(() => {
    const videoEl = videoRef.current;
    if (!videoEl) return;
    videoEl.muted = muted;
    videoEl.volume = volume;
  }, [muted, volume]);

  // Aplica manifesto (inicial, novo segmento ou FIFO sem recriar MediaSource).
  useLayoutEffect(() => {
    if (!manifest || !controllerRef.current) return;
    void controllerRef.current.applyManifest(manifest);
  }, [manifest]);

  // Aplica seeks explícitos vindos da timeline/teclado.
  useLayoutEffect(() => {
    if (!seekRequest || !controllerRef.current) return;
    void controllerRef.current.seekToVisualSec(seekRequest.visualMs / 1000);
  }, [seekRequest]);

  const togglePlayPause = useCallback(async () => {
    const ctrl = controllerRef.current;
    if (!ctrl || !axis || axis.segments.length === 0) return;
    if (isPlaying) {
      ctrl.pause();
    } else {
      const selInSec =
        selectionInVisualMs !== null ? selectionInVisualMs / 1000 : null;
      try {
        await ctrl.play(selInSec);
      } catch {
        // Autoplay/interação cancelada tratada silenciosamente
      }
    }
  }, [axis, isPlaying, selectionInVisualMs]);

  // Disparo via atalho Espaço vindo do workspace da timeline.
  const prevPlayNonceRef = useRef(playToggleNonce);
  useEffect(() => {
    if (playToggleNonce !== prevPlayNonceRef.current) {
      prevPlayNonceRef.current = playToggleNonce;
      void togglePlayPause();
    }
  }, [playToggleNonce, togglePlayPause]);

  const stepSeconds = useCallback(
    (deltaSec: number) => {
      if (!axis || !controllerRef.current) return;
      const targetSec = Math.max(
        axis.minVisualTimeSec,
        Math.min(axis.maxVisualTimeSec, playheadVisualMs / 1000 + deltaSec)
      );
      onPlayheadChange(Math.round(targetSec * 1000));
      void controllerRef.current.seekToVisualSec(targetSec);
    },
    [axis, playheadVisualMs, onPlayheadChange]
  );

  const totalVisualMs = axis ? Math.round(axis.maxVisualTimeSec * 1000) : 0;
  const hasMedia = Boolean(axis && axis.segments.length > 0);

  return (
    <div className="flex flex-1 min-h-0 flex-col rounded-md border border-border-subtle bg-bg-surface overflow-hidden">
      {/* Palco 16:9 preservando aspecto sem deformar */}
      <div className="relative flex flex-1 min-h-0 w-full items-center justify-center bg-[#07090E]">
        <video
          ref={videoRef}
          playsInline
          preload="none"
          className={`absolute inset-0 h-full w-full object-contain ${
            status.phase === "fallback" ? "hidden" : "block"
          }`}
        />

        {!hasMedia && status.phase !== "fallback" && (
          <div className="absolute inset-0 flex flex-col items-center justify-center p-6 text-center">
            <p className="text-sm font-medium text-text-primary">
              Nenhuma gravação selecionada
            </p>
            <p className="mt-1 max-w-sm text-xs text-text-secondary">
              Ative a captura e abra um jogo. Os primeiros segundos aparecerão aqui.
            </p>
          </div>
        )}

        {status.phase === "fallback" && (
          <div className="absolute inset-0 flex flex-col items-center justify-center gap-3 bg-bg-base/95 p-6 text-center">
            {fallbackThumbnailUrl && (
              <img
                src={fallbackThumbnailUrl}
                crossOrigin="anonymous"
                alt="Miniatura do instante selecionado"
                className="max-h-40 rounded border border-border-subtle object-contain opacity-90"
              />
            )}
            <div className="flex items-center gap-2 text-sm font-medium text-red-200">
              <AlertTriangle className="h-4 w-4 shrink-0 text-recording" aria-hidden="true" />
              <span>Player indisponível temporariamente</span>
            </div>
            <p className="max-w-lg text-xs text-text-secondary">
              {status.errorReason ??
                "Falha ao reproduzir o vídeo. A timeline e a exportação permanecem ativas."}
            </p>
            <button
              type="button"
              onClick={() => void controllerRef.current?.retry()}
              className="flex items-center gap-1.5 rounded-md border border-accent/60 bg-accent px-3 py-1.5 text-xs font-medium text-text-primary hover:bg-accent-hover"
            >
              <RotateCcw className="h-3.5 w-3.5" aria-hidden="true" />
              <span>Tentar novamente</span>
            </button>
          </div>
        )}
      </div>

      {/* Barra de transporte e áudio local */}
      <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border-subtle bg-bg-surface px-4 py-2">
        <div className="flex items-center gap-2">
          <button
            type="button"
            onClick={() => stepSeconds(-10)}
            disabled={!hasMedia || status.phase === "fallback"}
            title="Voltar 10 segundos"
            aria-label="Voltar 10 segundos"
            className="flex items-center gap-1 rounded border border-border-subtle bg-bg-elevated px-2.5 py-1.5 text-xs font-medium text-text-primary hover:border-accent/60 disabled:opacity-40"
          >
            <SkipBack className="h-3.5 w-3.5" aria-hidden="true" />
            <span className="tabular-nums">−10 s</span>
          </button>

          <button
            type="button"
            onClick={() => void togglePlayPause()}
            disabled={!hasMedia || status.phase === "fallback"}
            title={isPlaying ? "Pausar (Espaço)" : "Reproduzir (Espaço)"}
            aria-label={isPlaying ? "Pausar" : "Reproduzir"}
            className="flex items-center gap-1.5 rounded border border-accent/60 bg-accent px-3.5 py-1.5 text-xs font-medium text-text-primary hover:bg-accent-hover disabled:opacity-40"
          >
            {isPlaying ? (
              <Pause className="h-3.5 w-3.5" aria-hidden="true" />
            ) : (
              <Play className="h-3.5 w-3.5" aria-hidden="true" />
            )}
            <span>{isPlaying ? "Pausar" : "Reproduzir"}</span>
          </button>

          <button
            type="button"
            onClick={() => stepSeconds(10)}
            disabled={!hasMedia || status.phase === "fallback"}
            title="Avançar 10 segundos"
            aria-label="Avançar 10 segundos"
            className="flex items-center gap-1 rounded border border-border-subtle bg-bg-elevated px-2.5 py-1.5 text-xs font-medium text-text-primary hover:border-accent/60 disabled:opacity-40"
          >
            <span className="tabular-nums">+10 s</span>
            <SkipForward className="h-3.5 w-3.5" aria-hidden="true" />
          </button>

          <span className="ml-2 font-mono text-xs tabular-nums text-text-primary">
            {formatTimelineClock(playheadVisualMs, true)}
            <span className="text-text-secondary">
              {" "}
              / {formatTimelineClock(totalVisualMs, false)}
            </span>
          </span>
        </div>

        <div className="flex items-center gap-3">
          {status.notice && (
            <span className="max-w-md truncate text-[11px] text-amber-200" title={status.notice}>
              {status.notice}
            </span>
          )}

          {/* Controle de volume/mute independente do mixer de gravação */}
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => setMuted((m) => !m)}
              aria-label={muted ? "Ativar som do player" : "Silenciar player"}
              title="Mute local do player (não altera o áudio gravado)"
              className="rounded border border-border-subtle bg-bg-elevated p-1.5 text-text-secondary hover:text-text-primary"
            >
              {muted || volume === 0 ? (
                <VolumeX className="h-3.5 w-3.5" aria-hidden="true" />
              ) : (
                <Volume2 className="h-3.5 w-3.5" aria-hidden="true" />
              )}
            </button>
            <input
              type="range"
              min={0}
              max={1}
              step={0.05}
              value={muted ? 0 : volume}
              onChange={(e) => {
                const next = Number(e.target.value);
                setVolume(next);
                if (next > 0 && muted) setMuted(false);
              }}
              aria-label="Volume local do player"
              className="h-1.5 w-24 cursor-pointer accent-accent"
            />
          </div>
        </div>
      </div>
    </div>
  );
}
