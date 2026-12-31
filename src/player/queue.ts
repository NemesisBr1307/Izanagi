import { resolveMediaUrl } from "../bridge/mediaUrl";
import type { PlaybackManifestDto } from "../bridge/types";
import {
  computeRunOffsets,
  findSegmentAtVisualSec,
  reconcileAxisWithManifest,
  type AxisRun,
  type AxisSegment,
  type VisualAxisState,
} from "./axis";

export const MAX_CONCURRENT_MEDIA_REQUESTS = 4;
export const MAX_PENDING_MEDIA_BYTES = 32 * 1024 * 1024; // 32 MiB
export const BUFFER_BEHIND_SEC = 15;
export const BUFFER_AHEAD_SEC = 30;
export const INIT_RESERVE_ESTIMATE_BYTES = 64 * 1024;
const SEALED_END_EPSILON_SEC = 0.08;

export interface TimeRangesLike {
  readonly length: number;
  start(index: number): number;
  end(index: number): number;
}

export interface SourceBufferLike {
  mode: string;
  readonly updating: boolean;
  timestampOffset: number;
  appendWindowStart: number;
  appendWindowEnd: number;
  readonly buffered: TimeRangesLike;
  appendBuffer(data: ArrayBuffer | ArrayBufferView): void;
  remove(start: number, end: number): void;
  abort(): void;
  addEventListener(type: string, listener: EventListenerOrEventListenerObject): void;
  removeEventListener(type: string, listener: EventListenerOrEventListenerObject): void;
}

export interface MediaSourceLike {
  readonly readyState: string;
  duration: number;
  addSourceBuffer(mimeType: string): SourceBufferLike;
  endOfStream?(): void;
  addEventListener(type: string, listener: EventListenerOrEventListenerObject): void;
  removeEventListener(type: string, listener: EventListenerOrEventListenerObject): void;
}

export interface VideoElementLike {
  currentTime: number;
  paused: boolean;
  muted: boolean;
  volume: number;
  src: string;
  readonly buffered: TimeRangesLike;
  play(): Promise<void> | void;
  pause(): void;
  load(): void;
  removeAttribute(name: string): void;
}

export interface FetchResponseLike {
  status: number;
  ok: boolean;
  arrayBuffer(): Promise<ArrayBuffer>;
}

export type FetchLike = (
  url: string,
  init?: { signal?: AbortSignal; mode?: RequestMode }
) => Promise<FetchResponseLike>;

export interface MseRuntimeEnv {
  createMediaSource: () => MediaSourceLike;
  isTypeSupported: (mime: string) => boolean;
  createObjectURL: (ms: MediaSourceLike) => string;
  revokeObjectURL: (url: string) => void;
  fetch: FetchLike;
}

export function createBrowserMseEnv(): MseRuntimeEnv {
  return {
    createMediaSource: () => new MediaSource() as unknown as MediaSourceLike,
    isTypeSupported: (mime) =>
      typeof MediaSource !== "undefined" && MediaSource.isTypeSupported(mime),
    createObjectURL: (ms) => URL.createObjectURL(ms as unknown as MediaSource),
    revokeObjectURL: (url) => URL.revokeObjectURL(url),
    fetch: (url, init) => fetch(url, init),
  };
}

export type PlayerPhase = "idle" | "loading" | "ready" | "fallback";

export interface PlayerStatusSnapshot {
  phase: PlayerPhase;
  notice: string | null;
  errorReason: string | null;
  mediaSourceGeneration: number;
  inFlightRequests: number;
  pendingBytes: number;
  minVisualTimeSec: number;
  maxVisualTimeSec: number;
  mixAbsentSegmentCount: number;
}

interface QueuedOp {
  kind: "init" | "segment" | "remove" | "abort";
  run: () => Promise<void>;
  bytesToRelease?: number;
}

/**
 * Fila serializada independente por `SourceBuffer`, garantindo `updateend` + `!updating`
 * antes de avançar para a próxima operação e suportando barreira dupla.
 */
export class SourceBufferOpQueue {
  private readonly buffer: SourceBufferLike;
  private readonly ops: QueuedOp[] = [];
  private processing = false;
  private disposed = false;
  private idleResolvers: Array<() => void> = [];
  private readonly onBytesReleased: (bytes: number) => void;
  private readonly onError: (err: unknown) => void;

  constructor(
    buffer: SourceBufferLike,
    onBytesReleased: (bytes: number) => void,
    onError: (err: unknown) => void
  ) {
    this.buffer = buffer;
    this.onBytesReleased = onBytesReleased;
    this.onError = onError;
  }

  enqueue(op: QueuedOp): void {
    if (this.disposed) {
      if (op.bytesToRelease) this.onBytesReleased(op.bytesToRelease);
      return;
    }
    this.ops.push(op);
    if (!this.processing) {
      void this.drain();
    }
  }

  clearPending(preserveInit = true): void {
    const kept: QueuedOp[] = [];
    while (this.ops.length > 0) {
      const op = this.ops.shift()!;
      if (preserveInit && op.kind === "init") {
        kept.push(op);
      } else if (op.bytesToRelease) {
        this.onBytesReleased(op.bytesToRelease);
      }
    }
    this.ops.push(...kept);
  }

  dispose(): void {
    this.disposed = true;
    this.clearPending(false);
    this.flushIdleWaiters();
  }

  isIdle(): boolean {
    return !this.processing && this.ops.length === 0 && !this.buffer.updating;
  }

  waitUntilIdle(): Promise<void> {
    if (this.isIdle() || this.disposed) {
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      this.idleResolvers.push(resolve);
    });
  }

  async waitForUpdateEnd(): Promise<void> {
    if (!this.buffer.updating || this.disposed) return;
    await new Promise<void>((resolve) => {
      const onDone = () => {
        this.buffer.removeEventListener("updateend", onDone);
        this.buffer.removeEventListener("error", onDone);
        resolve();
      };
      this.buffer.addEventListener("updateend", onDone);
      this.buffer.addEventListener("error", onDone);
    });
  }

  private flushIdleWaiters(): void {
    while (this.idleResolvers.length > 0) {
      const fn = this.idleResolvers.shift();
      fn?.();
    }
  }

  private async drain(): Promise<void> {
    if (this.processing) return;
    this.processing = true;
    try {
      while (!this.disposed && this.ops.length > 0) {
        const op = this.ops.shift()!;
        try {
          await this.waitForUpdateEnd();
          if (this.disposed) {
            if (op.bytesToRelease) this.onBytesReleased(op.bytesToRelease);
            break;
          }
          await op.run();
          await this.waitForUpdateEnd();
        } catch (err) {
          if (!this.disposed) {
            this.onError(err);
          }
        } finally {
          if (op.bytesToRelease) {
            this.onBytesReleased(op.bytesToRelease);
          }
        }
      }
    } finally {
      this.processing = false;
      if (this.ops.length === 0) {
        this.flushIdleWaiters();
      } else if (!this.disposed) {
        void this.drain();
      }
    }
  }
}

export function isTimeBuffered(ranges: TimeRangesLike, timeSec: number, tolerance = 0.05): boolean {
  for (let i = 0; i < ranges.length; i += 1) {
    if (timeSec >= ranges.start(i) - tolerance && timeSec <= ranges.end(i) + tolerance) {
      return true;
    }
  }
  return false;
}

export function findBufferedIntersectionGap(
  videoRanges: TimeRangesLike,
  audioRanges: TimeRangesLike,
  atSec: number
): { hasVideoOnlyGap: boolean; nextAudioStartSec: number | null } {
  const videoOk = isTimeBuffered(videoRanges, atSec, 0.05);
  const audioOk = isTimeBuffered(audioRanges, atSec, 0.05);
  if (!videoOk || audioOk) {
    return { hasVideoOnlyGap: false, nextAudioStartSec: null };
  }
  let nextAudio: number | null = null;
  for (let i = 0; i < audioRanges.length; i += 1) {
    const s = audioRanges.start(i);
    if (s > atSec) {
      nextAudio = s;
      break;
    }
  }
  return { hasVideoOnlyGap: true, nextAudioStartSec: nextAudio };
}

export interface DualBufferPlayerCallbacks {
  onStatusChange?: (status: PlayerStatusSnapshot) => void;
  onManifestStale?: () => void;
  onAxisUpdated?: (axis: VisualAxisState) => void;
}

/**
 * Orquestrador MSE de dois `SourceBuffer`s independentes (vídeo H.264 + áudio Mix AAC)
 * implementando integralmente a Spec §5.1–§5.4:
 * - teto global de 4 requisições simultâneas e 32 MiB reservados antes do `fetch`;
 * - eixo visual estável sob FIFO (sem recriar `MediaSource`);
 * - `appendWindowStart/End` exclusivo do áudio com restauração prévia de `Infinity`;
 * - tratamento de `204 No Content`, `410 Gone`, `QuotaExceededError`, seek com `AbortController`
 *   + fragmento anterior de áudio, 1 tentativa de reconstrução e fallback com miniatura.
 */
export class DualBufferMseController {
  private readonly video: VideoElementLike;
  private readonly env: MseRuntimeEnv;
  private readonly callbacks: DualBufferPlayerCallbacks;

  private axis: VisualAxisState | null = null;
  private manifest: PlaybackManifestDto | null = null;

  private mediaSource: MediaSourceLike | null = null;
  private objectUrl: string | null = null;
  private videoSb: SourceBufferLike | null = null;
  private audioSb: SourceBufferLike | null = null;
  private videoQueue: SourceBufferOpQueue | null = null;
  private audioQueue: SourceBufferOpQueue | null = null;

  private phase: PlayerPhase = "idle";
  private notice: string | null = null;
  private errorReason: string | null = null;
  private mediaSourceGeneration = 0;
  private unrecoverableRetries = 0;
  private disposed = false;

  // Orçamento estrito: <= 4 requisições e <= 32 MiB pendentes no total.
  private inFlightRequests = 0;
  private pendingBytes = 0;
  private activeAbortControllers = new Set<AbortController>();

  private videoInitLoaded = false;
  private audioInitLoaded = false;
  private appendedVideoSeqs = new Set<number>();
  private appendedAudioSeqs = new Set<number>();
  private inFlightVideoSeqs = new Set<number>();
  private inFlightAudioSeqs = new Set<number>();
  private mixAbsentSeqs = new Set<number>();
  private expiredSeqs = new Set<number>();
  private lastVideoRunNo: number | null = null;
  private lastAudioRunNo: number | null = null;
  private initialSeekApplied = false;
  private scheduling = false;
  private seekSequence = 0;
  private pendingSeek: number | null = null;

  constructor(
    video: VideoElementLike,
    env: MseRuntimeEnv,
    callbacks: DualBufferPlayerCallbacks = {}
  ) {
    this.video = video;
    this.env = env;
    this.callbacks = callbacks;
  }

  getStatus(): PlayerStatusSnapshot {
    return {
      phase: this.phase,
      notice: this.notice,
      errorReason: this.errorReason,
      mediaSourceGeneration: this.mediaSourceGeneration,
      inFlightRequests: this.inFlightRequests,
      pendingBytes: this.pendingBytes,
      minVisualTimeSec: this.axis?.minVisualTimeSec ?? 0,
      maxVisualTimeSec: this.axis?.maxVisualTimeSec ?? 0,
      mixAbsentSegmentCount: this.mixAbsentSeqs.size,
    };
  }

  getAxis(): VisualAxisState | null {
    return this.axis;
  }

  /**
   * Atualiza o manifesto de reprodução (inicial, novo segmento selado ou rotação FIFO).
   * Rotação FIFO no prefixo NÃO recria o `MediaSource`: apenas enfileira `remove(0, minVisualTime)`.
   */
  async applyManifest(manifest: PlaybackManifestDto): Promise<void> {
    if (this.disposed) return;

    const prevAxis = this.axis;
    const reconciled = reconcileAxisWithManifest(prevAxis, manifest);
    this.expiredSeqs.clear();
    this.manifest = manifest;
    this.axis = reconciled.axis;
    this.callbacks.onAxisUpdated?.(reconciled.axis);

    if (reconciled.axis.primingNotices.length > 0 && !this.notice) {
      this.notice = reconciled.axis.primingNotices[0];
    }

    if (reconciled.axis.segments.length === 0) {
      this.phase = "idle";
      this.emitStatus();
      return;
    }

    const needsFreshMs = !this.mediaSource || reconciled.requiresMediaSourceRebuild;
    if (needsFreshMs) {
      this.unrecoverableRetries = 0;
      this.initialSeekApplied = false;
      await this.rebuildMediaSource();
      return;
    }

    // Sem recriação do MediaSource: atualiza duração se necessário e aplica remoção FIFO de prefixo.
    if (reconciled.evictBeforeSec !== null && reconciled.evictBeforeSec > 0) {
      const cutSec = reconciled.evictBeforeSec;
      if ((this.pendingSeek ?? this.video.currentTime) < cutSec) {
        this.notice = "O trecho anterior expirou pelo limite de retenção; reposicionado no início disponível.";
        await this.seekToVisualSec(cutSec);
      }
      if (!this.isSeeking()) {
        this.enqueueBufferRemove("video", 0, cutSec);
        this.enqueueBufferRemove("audio", 0, cutSec);
        await this.waitForDualBarrier();
      }
    }

    this.scheduleWindow(this.video.currentTime);
    this.emitStatus();
  }

  /**
   * Reconstrução explícita após falha (botão "Tentar novamente").
   */
  async retry(): Promise<void> {
    if (this.disposed || !this.manifest) return;
    this.unrecoverableRetries = 0;
    this.errorReason = null;
    this.notice = null;
    await this.rebuildMediaSource();
  }

  /**
   * Seek determinístico: aborta requisições obsoletas, limpa pendências, carrega IDR alvo
   * e fragmento anterior de áudio quando necessário, aguarda barreira dupla e move `currentTime`.
   */
  async seekToVisualSec(targetSec: number): Promise<void> {
    if (this.disposed || !this.axis || this.axis.segments.length === 0) return;

    const seq = ++this.seekSequence;
    this.pendingSeek = targetSec;
    // O init pertence à sessão e não deve ser cancelado por um clique durante o carregamento.
    if (this.phase !== "ready") return;
    const axis = this.axis;
    const clamped = Math.max(axis.minVisualTimeSec, Math.min(axis.maxVisualTimeSec, targetSec));
    this.abortInFlightFetches();
    this.videoQueue?.clearPending();
    this.audioQueue?.clearPending();
    const seg = findSegmentAtVisualSec(axis, clamped);
    if (seg) {
      const jobs: Promise<void>[] = [];
      if (this.videoSb && !isTimeBuffered(this.videoSb.buffered, clamped)) {
        this.appendedVideoSeqs.delete(seg.seq);
        jobs.push(this.fetchAndQueueSegment("video", seg));
      }
      if (this.audioSb && !isTimeBuffered(this.audioSb.buffered, clamped)) {
        this.appendedAudioSeqs.delete(seg.seq);
        if (!this.mixAbsentSeqs.has(seg.seq)) jobs.push(this.fetchAndQueueSegment("audio", seg));
        const prev = axis.segments[axis.segments.indexOf(seg) - 1];
        if (prev && prev.runNo === seg.runNo && !this.mixAbsentSeqs.has(prev.seq)
            && !isTimeBuffered(this.audioSb.buffered, prev.visualEndSec - 0.05)) {
          this.appendedAudioSeqs.delete(prev.seq);
          jobs.push(this.fetchAndQueueSegment("audio", prev));
        }
      }
      await Promise.all(jobs);
      if (seq !== this.seekSequence) return;
    }
    await this.waitForDualBarrier();
    if (this.disposed || seq !== this.seekSequence) return;
    this.video.currentTime = clamped;
    this.pendingSeek = null;
    this.checkAudioIntersectionAt(clamped);
    this.scheduleWindow(clamped);
    this.evictOutsideWindow(clamped);
    this.emitStatus();
  }

  isSeeking(): boolean {
    return this.pendingSeek !== null;
  }

  /**
   * Inicia reprodução respeitando a regra da Spec §5.4:
   * apertar Play no fim selado salta para o `In` da seleção (se válido) ou para o 1º ponto disponível.
   */
  async play(selectionInVisualSec?: number | null): Promise<void> {
    if (this.disposed || !this.axis || this.phase === "fallback") return;

    const atEnd =
      this.video.currentTime >= this.axis.maxVisualTimeSec - SEALED_END_EPSILON_SEC;
    if (atEnd) {
      const target =
        selectionInVisualSec !== null &&
        selectionInVisualSec !== undefined &&
        selectionInVisualSec >= this.axis.minVisualTimeSec &&
        selectionInVisualSec < this.axis.maxVisualTimeSec - SEALED_END_EPSILON_SEC
          ? selectionInVisualSec
          : this.axis.minVisualTimeSec;
      await this.seekToVisualSec(target);
    } else {
      await this.waitForDualBarrier();
    }

    if (this.disposed) return;
    this.scheduleWindow(this.video.currentTime);
    await this.video.play();
  }

  pause(): void {
    if (this.disposed) return;
    this.video.pause();
  }

  /**
   * Chamado em `timeupdate` ou `requestVideoFrameCallback`: mantém janela 15 s atrás / 30 s à frente
   * e trata lacunas de áudio Mix ausente (204) sem travar silenciosamente.
   */
  onPlaybackProgress(currentTimeSec: number): void {
    if (this.disposed || !this.axis || this.phase !== "ready") return;
    if (this.isSeeking()) return;
    this.checkAudioIntersectionAt(currentTimeSec);
    this.evictOutsideWindow(currentTimeSec);
    this.scheduleWindow(currentTimeSec);
  }

  /**
   * Limpeza 100% idempotente sob React 19 StrictMode.
   */
  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.teardownMediaSource();
  }

  private emitStatus(): void {
    this.callbacks.onStatusChange?.(this.getStatus());
  }

  private abortInFlightFetches(): void {
    for (const ac of this.activeAbortControllers) {
      try {
        ac.abort();
      } catch {
        // Ignora abort repetido
      }
    }
    this.activeAbortControllers.clear();
    this.inFlightVideoSeqs.clear();
    this.inFlightAudioSeqs.clear();
  }

  private teardownMediaSource(): void {
    ++this.seekSequence;
    this.pendingSeek = null;
    this.phase = "idle";
    this.abortInFlightFetches();
    this.videoQueue?.dispose();
    this.audioQueue?.dispose();
    this.videoQueue = null;
    this.audioQueue = null;
    this.videoSb = null;
    this.audioSb = null;
    this.mediaSource = null;
    this.videoInitLoaded = false;
    this.audioInitLoaded = false;
    this.appendedVideoSeqs.clear();
    this.appendedAudioSeqs.clear();
    this.mixAbsentSeqs.clear();
    this.expiredSeqs.clear();
    this.lastVideoRunNo = null;
    this.lastAudioRunNo = null;
    this.inFlightRequests = 0;
    this.pendingBytes = 0;

    if (this.objectUrl) {
      try {
        this.env.revokeObjectURL(this.objectUrl);
      } catch {
        // Ignora se já revogado
      }
      this.objectUrl = null;
    }

    try {
      this.video.pause();
      this.video.removeAttribute("src");
      this.video.load();
    } catch {
      // Ignora em ambiente headless/test
    }
  }

  private async rebuildMediaSource(): Promise<void> {
    if (this.disposed || !this.manifest || !this.axis) return;

    this.teardownMediaSource();
    this.phase = "loading";
    this.errorReason = null;
    this.mediaSourceGeneration += 1;
    const genToken = this.mediaSourceGeneration;
    this.emitStatus();

    const videoMime = `video/mp4; codecs="${this.manifest.videoCodec}"`;
    const audioMime = `audio/mp4; codecs="${this.manifest.audioCodec}"`;

    if (!this.env.isTypeSupported(videoMime) || !this.env.isTypeSupported(audioMime)) {
      this.enterFallback(
        "Este formato de vídeo não pode ser reproduzido aqui. Você ainda pode selecionar e salvar clipes."
      );
      return;
    }

    const ms = this.env.createMediaSource();
    const url = this.env.createObjectURL(ms);
    this.mediaSource = ms;
    this.objectUrl = url;

    const opened = await new Promise<boolean>((resolve) => {
      if (ms.readyState === "open") {
        resolve(true);
        return;
      }
      const onOpen = () => {
        ms.removeEventListener("sourceopen", onOpen);
        resolve(true);
      };
      ms.addEventListener("sourceopen", onOpen);
      this.video.src = url;
    });

    if (!opened || this.disposed || genToken !== this.mediaSourceGeneration) {
      return;
    }

    try {
      const vSb = ms.addSourceBuffer(videoMime);
      const aSb = ms.addSourceBuffer(audioMime);
      vSb.mode = "segments";
      aSb.mode = "segments";

      this.videoSb = vSb;
      this.audioSb = aSb;
      this.videoQueue = new SourceBufferOpQueue(
        vSb,
        (bytes) => this.releasePendingBytes(bytes),
        (err) => this.handleSourceBufferError("video", err)
      );
      this.audioQueue = new SourceBufferOpQueue(
        aSb,
        (bytes) => this.releasePendingBytes(bytes),
        (err) => this.handleSourceBufferError("audio", err)
      );

      await this.ensureInitSegmentsLoaded();
      if (this.disposed || genToken !== this.mediaSourceGeneration) return;

      this.phase = "ready";
      // Inicia pausado no último quadro reproduzível antes do fim selado (Spec §5.4).
      if ((!this.initialSeekApplied || this.isSeeking()) && this.axis) {
        this.initialSeekApplied = true;
        const startPos = Math.max(
          this.axis.minVisualTimeSec,
          this.axis.maxVisualTimeSec - 0.05
        );
        this.video.pause();
        await this.seekToVisualSec(this.pendingSeek ?? startPos);
      }
      this.emitStatus();
    } catch (err) {
      await this.handleUnrecoverableError(err);
    }
  }

  private async waitForDualBarrier(): Promise<void> {
    await Promise.all([
      this.videoQueue?.waitUntilIdle() ?? Promise.resolve(),
      this.audioQueue?.waitUntilIdle() ?? Promise.resolve(),
    ]);
  }

  private reserveBudget(estimatedBytes: number): boolean {
    const safeEst = Math.max(1024, Math.min(estimatedBytes, MAX_PENDING_MEDIA_BYTES));
    if (this.inFlightRequests >= MAX_CONCURRENT_MEDIA_REQUESTS) {
      return false;
    }
    if (this.pendingBytes + safeEst > MAX_PENDING_MEDIA_BYTES) {
      return false;
    }
    this.inFlightRequests += 1;
    this.pendingBytes += safeEst;
    this.emitStatus();
    return true;
  }

  private finishRequestSlot(): void {
    this.inFlightRequests = Math.max(0, this.inFlightRequests - 1);
    this.emitStatus();
  }

  private releasePendingBytes(bytes: number): void {
    this.pendingBytes = Math.max(0, this.pendingBytes - bytes);
    this.emitStatus();
    if (!this.disposed && this.axis && this.phase === "ready") {
      this.scheduleWindow(this.video.currentTime);
    }
  }

  private async ensureInitSegmentsLoaded(): Promise<void> {
    if (!this.manifest || this.disposed) return;
    const tasks: Array<Promise<void>> = [];
    if (!this.videoInitLoaded) {
      tasks.push(this.fetchAndQueueInit("video", this.manifest.videoInitUrl));
    }
    if (!this.audioInitLoaded) {
      tasks.push(this.fetchAndQueueInit("audio", this.manifest.audioInitUrl));
    }
    if (tasks.length > 0) {
      await Promise.all(tasks);
      await this.waitForDualBarrier();
    }
  }

  private async fetchAndQueueInit(kind: "video" | "audio", rawUrl: string): Promise<void> {
    if (this.disposed) return;
    const sb = kind === "video" ? this.videoSb : this.audioSb;
    const queue = kind === "video" ? this.videoQueue : this.audioQueue;
    if (!sb || !queue) return;

    const reserved = INIT_RESERVE_ESTIMATE_BYTES;
    if (!this.reserveBudget(reserved)) {
      return;
    }

    const genToken = this.mediaSourceGeneration;
    const ac = new AbortController();
    let slotReleased = false;
    const releaseSlotOnce = () => {
      if (!slotReleased) {
        slotReleased = true;
        this.finishRequestSlot();
      }
    };
    ac.signal.addEventListener("abort", releaseSlotOnce, { once: true });
    this.activeAbortControllers.add(ac);

    let handedToQueue = false;
    try {
      const resolvedUrl = resolveMediaUrl(rawUrl);
      const resp = await this.env.fetch(resolvedUrl, { signal: ac.signal, mode: "cors" });
      if (resp.status === 410) {
        this.callbacks.onManifestStale?.();
        return;
      }
      if (!resp.ok) {
        throw new Error(`Falha HTTP ${resp.status} ao carregar init de ${kind}`);
      }
      const data = await resp.arrayBuffer();
      if (this.disposed || genToken !== this.mediaSourceGeneration) return;

      handedToQueue = true;
      queue.enqueue({
        kind: "init",
        bytesToRelease: reserved,
        run: async () => {
          await this.appendWithQuotaRetry(kind, sb, data);
          if (kind === "video") this.videoInitLoaded = true;
          else this.audioInitLoaded = true;
        },
      });
    } catch (err) {
      if ((err as { name?: string })?.name !== "AbortError") {
        await this.handleUnrecoverableError(err);
      }
    } finally {
      this.activeAbortControllers.delete(ac);
      releaseSlotOnce();
      if (!handedToQueue) {
        this.releasePendingBytes(reserved);
      }
    }
  }

  private scheduleWindow(centerSec: number): void {
    if (this.disposed || !this.axis || this.isSeeking() || this.scheduling || this.phase !== "ready") return;
    this.scheduling = true;
    try {
      const windowEnd = Math.min(this.axis.maxVisualTimeSec, centerSec + BUFFER_AHEAD_SEC);
      const candidates = this.axis.segments.filter(
        (seg) => seg.visualEndSec >= centerSec - 0.1 && seg.visualStartSec <= windowEnd
      );

      for (const seg of candidates) {
        if (this.inFlightRequests >= MAX_CONCURRENT_MEDIA_REQUESTS) break;
        if (this.expiredSeqs.has(seg.seq)) continue;
        if (!this.appendedVideoSeqs.has(seg.seq) && !this.inFlightVideoSeqs.has(seg.seq)) {
          void this.fetchAndQueueSegment("video", seg);
        }
        if (this.inFlightRequests >= MAX_CONCURRENT_MEDIA_REQUESTS) break;
        if (
          !this.appendedAudioSeqs.has(seg.seq) &&
          !this.inFlightAudioSeqs.has(seg.seq) &&
          !this.mixAbsentSeqs.has(seg.seq)
        ) {
          void this.fetchAndQueueSegment("audio", seg);
        }
      }
    } finally {
      this.scheduling = false;
    }
  }

  private async fetchAndQueueSegment(
    kind: "video" | "audio",
    seg: AxisSegment
  ): Promise<void> {
    if (this.disposed || !this.axis) return;
    const sb = kind === "video" ? this.videoSb : this.audioSb;
    const queue = kind === "video" ? this.videoQueue : this.audioQueue;
    if (!sb || !queue) return;

    const inFlightSet = kind === "video" ? this.inFlightVideoSeqs : this.inFlightAudioSeqs;
    const appendedSet = kind === "video" ? this.appendedVideoSeqs : this.appendedAudioSeqs;
    if (inFlightSet.has(seg.seq) || appendedSet.has(seg.seq)) return;

    // Reserva orçamento ANTES do fetch usando `sizeBytes` do manifesto (Spec §5.4).
    const estimatedBytes = Math.min(MAX_PENDING_MEDIA_BYTES, Math.max(
      16 * 1024,
      kind === "video" ? Math.round(seg.sizeBytes * 0.85) : Math.round(seg.sizeBytes * 0.15)
    ));
    if (!this.reserveBudget(estimatedBytes)) {
      return;
    }

    const run = this.axis.runs.find((r) => r.runNo === seg.runNo);
    if (!run) {
      this.finishRequestSlot();
      this.releasePendingBytes(estimatedBytes);
      return;
    }

    inFlightSet.add(seg.seq);
    const genToken = this.mediaSourceGeneration;
    const ac = new AbortController();
    this.activeAbortControllers.add(ac);

    const sequence = this.seekSequence;
    let handedToQueue = false;
    let released = false;
    const release = () => {
      if (released) return;
      released = true;
      this.finishRequestSlot();
      if (!handedToQueue) {
        inFlightSet.delete(seg.seq);
        this.releasePendingBytes(estimatedBytes);
      }
    };
    ac.signal.addEventListener("abort", release, { once: true });
    try {
      const rawUrl = kind === "video" ? seg.videoUrl : seg.audioUrl;
      const resp = await this.env.fetch(resolveMediaUrl(rawUrl), {
        signal: ac.signal,
        mode: "cors",
      });

      if (ac.signal.aborted || this.disposed || genToken !== this.mediaSourceGeneration) return;

      if (resp.status === 410) {
        // Não reagendar a mesma leitura expirada ao devolver a reserva.
        if (!this.expiredSeqs.has(seg.seq)) {
          this.expiredSeqs.add(seg.seq);
          this.callbacks.onManifestStale?.();
        }
        return;
      }

      if (resp.status === 204 && kind === "audio") {
        // Mix ausente neste fragmento: nunca faz append vazio nem substitui por outra faixa.
        this.mixAbsentSeqs.add(seg.seq);
        this.notice = "Este trecho não tem som.";
        if (!this.isSeeking()) this.checkAudioIntersectionAt(this.video.currentTime);
        this.emitStatus();
        return;
      }

      if (!resp.ok) {
        throw new Error(`Falha HTTP ${resp.status} no segmento #${seg.seq} (${kind})`);
      }

      const data = await resp.arrayBuffer();
      if (ac.signal.aborted || this.disposed || genToken !== this.mediaSourceGeneration) return;

      handedToQueue = true;
      queue.enqueue({
        kind: "segment",
        bytesToRelease: estimatedBytes,
        run: async () => {
          if (sequence !== this.seekSequence) return;
          this.configureBufferForRun(kind, sb, run);
          await this.appendWithQuotaRetry(kind, sb, data);
          if (sequence === this.seekSequence) {
            inFlightSet.delete(seg.seq);
            appendedSet.add(seg.seq);
          }
        },
      });
    } catch (err) {
      if (!ac.signal.aborted && (err as { name?: string })?.name !== "AbortError") {
        await this.handleUnrecoverableError(err);
      }
    } finally {
      this.activeAbortControllers.delete(ac);
      release();
    }
  }

  private configureBufferForRun(
    kind: "video" | "audio",
    sb: SourceBufferLike,
    run: AxisRun
  ): void {
    const offsets = computeRunOffsets(run);
    if (kind === "video") {
      if (this.lastVideoRunNo !== run.runNo) {
        sb.timestampOffset = offsets.offsetVideoSec;
        this.lastVideoRunNo = run.runNo;
      }
      return;
    }

    // Regra estrita da Spec §5.3:
    // 1) appendWindowStart/End APENAS no áudio;
    // 2) restaurar appendWindowEnd = Infinity ANTES de mudar appendWindowStart;
    // 3) manter appendWindowEnd = Infinity enquanto o run estiver aberto.
    if (this.lastAudioRunNo !== run.runNo || !run.isOpen) {
      sb.appendWindowEnd = Number.POSITIVE_INFINITY;
      sb.appendWindowStart = offsets.audioAppendWindowStartSec;
      sb.appendWindowEnd = offsets.audioAppendWindowEndSec;
      sb.timestampOffset = offsets.offsetAudioSec;
      this.lastAudioRunNo = run.runNo;
    }
  }

  private async appendWithQuotaRetry(
    kind: "video" | "audio",
    sb: SourceBufferLike,
    data: ArrayBuffer
  ): Promise<void> {
    try {
      sb.appendBuffer(data);
    } catch (err) {
      if ((err as { name?: string })?.name === "QuotaExceededError") {
        this.evictAggressivelyForQuota(kind, sb);
        const queue = kind === "video" ? this.videoQueue : this.audioQueue;
        if (queue) {
          await queue.waitForUpdateEnd();
        }
        // Tenta exatamente uma vez após liberar cota (Spec §5.4).
        sb.appendBuffer(data);
        return;
      }
      throw err;
    }
  }

  private evictAggressivelyForQuota(kind: "video" | "audio", sb: SourceBufferLike): void {
    const cur = this.video.currentTime;
    const ranges = sb.buffered;
    if (ranges.length === 0) return;

    const firstStart = ranges.start(0);
    const removeBefore = Math.max(firstStart, cur - 2);
    if (removeBefore > firstStart + 0.5) {
      const alignedEnd =
        kind === "video" ? this.alignVideoRemovalToIdr(removeBefore) : removeBefore;
      if (alignedEnd > firstStart) {
        sb.remove(firstStart, alignedEnd);
      }
    }
  }

  private evictOutsideWindow(currentTimeSec: number): void {
    if (!this.axis) return;
    const keepStart = Math.max(this.axis.minVisualTimeSec, currentTimeSec - BUFFER_BEHIND_SEC);
    const keepEnd = Math.min(this.axis.maxVisualTimeSec, currentTimeSec + BUFFER_AHEAD_SEC);

    if (this.videoSb && this.videoSb.buffered.length > 0) {
      const bufStart = this.videoSb.buffered.start(0);
      const alignedBack = this.alignVideoRemovalToIdr(keepStart);
      if (alignedBack > bufStart + 5) {
        this.enqueueBufferRemove("video", 0, alignedBack);
      }
      const bufEnd = this.videoSb.buffered.end(this.videoSb.buffered.length - 1);
      if (bufEnd > keepEnd + 10) {
        this.enqueueBufferRemove("video", keepEnd + 5, bufEnd + 1);
      }
    }

    if (this.audioSb && this.audioSb.buffered.length > 0) {
      const bufStart = this.audioSb.buffered.start(0);
      if (keepStart > bufStart + 5) {
        this.enqueueBufferRemove("audio", 0, keepStart);
      }
      const bufEnd = this.audioSb.buffered.end(this.audioSb.buffered.length - 1);
      if (bufEnd > keepEnd + 10) {
        this.enqueueBufferRemove("audio", keepEnd + 5, bufEnd + 1);
      }
    }
  }

  /**
   * Alinha a borda de remoção do vídeo ao início de um segmento (fronteira IDR)
   * com tolerância de um fragmento (Spec §5.4).
   */
  private alignVideoRemovalToIdr(targetSec: number): number {
    if (!this.axis || this.axis.segments.length === 0) return targetSec;
    let aligned = 0;
    for (const seg of this.axis.segments) {
      if (seg.visualStartSec <= targetSec) {
        aligned = seg.visualStartSec;
      } else {
        break;
      }
    }
    return aligned;
  }

  private enqueueBufferRemove(kind: "video" | "audio", start: number, end: number): void {
    const sb = kind === "video" ? this.videoSb : this.audioSb;
    const queue = kind === "video" ? this.videoQueue : this.audioQueue;
    if (!sb || !queue || end <= start) return;

    const seq = this.seekSequence;
    queue.enqueue({
      kind: "remove",
      run: async () => {
        if (seq !== this.seekSequence) return;
        sb.remove(start, end);
        if (this.axis) {
          const targetSet = kind === "video" ? this.appendedVideoSeqs : this.appendedAudioSeqs;
          for (const seg of this.axis.segments) {
            if (seg.visualStartSec < end && seg.visualEndSec > start) {
              targetSet.delete(seg.seq);
            }
          }
        }
      },
    });
  }

  private checkAudioIntersectionAt(atSec: number): void {
    if (!this.videoSb || !this.audioSb || this.mixAbsentSeqs.size === 0) return;
    const gap = findBufferedIntersectionGap(
      this.videoSb.buffered,
      this.audioSb.buffered,
      atSec
    );
    if (!gap.hasVideoOnlyGap) return;

    if (gap.nextAudioStartSec !== null && !this.video.paused) {
      this.notice =
        "Avançando para o próximo trecho com som.";
      this.video.currentTime = gap.nextAudioStartSec;
      this.emitStatus();
    } else if (!this.video.paused) {
      this.video.pause();
      this.notice =
        "Reprodução pausada no trecho sem som.";
      this.emitStatus();
    }
  }

  private handleSourceBufferError(kind: "video" | "audio", err: unknown): void {
    if (this.disposed) return;
    void this.handleUnrecoverableError(
      new Error(`Erro no buffer de ${kind}: ${err instanceof Error ? err.message : String(err)}`)
    );
  }

  private async handleUnrecoverableError(err: unknown): Promise<void> {
    if (this.disposed) return;
    console.error("Falha de reprodução", err);

    if (this.unrecoverableRetries < 1 && this.manifest) {
      this.unrecoverableRetries += 1;
      this.notice = "Recuperando player após erro de mídia...";
      this.emitStatus();
      await this.rebuildMediaSource();
      return;
    }

    this.enterFallback(
      "Não foi possível reproduzir o vídeo. Você ainda pode selecionar e salvar clipes."
    );
  }

  private enterFallback(reason: string): void {
    this.teardownMediaSource();
    this.phase = "fallback";
    this.errorReason = reason;
    this.emitStatus();
  }
}
