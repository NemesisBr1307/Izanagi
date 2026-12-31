import {
  parseDecimalBigInt,
  parseDecimalMs,
  type MultiRunStrategyName,
  type ThumbnailItemDto,
  type TimelineSegmentDto,
} from "../bridge/types";
import { resolveMediaUrl } from "../bridge/mediaUrl";
import { visualMsToOriginalMs, type VisualAxisState } from "../player/axis";

export const MIN_ZOOM_MS_PER_PX = 10;
export const MAX_ZOOM_MS_PER_PX = 6_000;
export const DEFAULT_CLIP_SELECTION_MS = 30_000;
export const MIN_TRIM_DURATION_MS = 500;
export const MIN_TRIM_HANDLE_HIT_PX = 24;
export const MIN_THUMB_CELLS = 1;
export const MAX_THUMB_CELLS = 64;
export const THUMB_LRU_MAX_ITEMS = 128;
export const THUMB_LRU_MAX_BYTES = 32 * 1024 * 1024; // 32 MiB

export function clamp(val: number, min: number, max: number): number {
  if (max < min) return min;
  return Math.max(min, Math.min(max, val));
}

/**
 * Régua `MM:SS` com minutos cumulativos (Spec §6.3), opcionalmente com décimos.
 */
export function formatTimelineClock(ms: number, showTenths = false): string {
  const safe = Math.max(0, Math.floor(ms));
  const totalSeconds = Math.floor(safe / 1000);
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  const mm = String(minutes).padStart(2, "0");
  const ss = String(seconds).padStart(2, "0");
  if (showTenths) {
    const tenths = Math.floor((safe % 1000) / 100);
    return `${mm}:${ss}.${tenths}`;
  }
  return `${mm}:${ss}`;
}

export function formatDurationCompact(ms: number): string {
  const totalSec = Math.max(0, Math.floor(ms / 1000));
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  const secs = totalSec % 60;
  if (hours > 0) {
    return `${hours}h${String(mins).padStart(2, "0")}m${String(secs).padStart(2, "0")}s`;
  }
  if (mins > 0) {
    return `${mins}m${String(secs).padStart(2, "0")}s`;
  }
  return `${secs}s`;
}

export function formatBytesPtBr(bytes: number): string {
  const safe = Math.max(0, bytes);
  if (safe >= 1_000_000_000) {
    return `${(safe / 1_000_000_000).toFixed(2).replace(".", ",")} GB`;
  }
  if (safe >= 1_000_000) {
    return `${(safe / 1_000_000).toFixed(1).replace(".", ",")} MB`;
  }
  if (safe >= 1_000) {
    return `${Math.round(safe / 1_000)} KB`;
  }
  return `${Math.round(safe)} B`;
}

/**
 * Seleciona clipe de 30 s úteis centrados no playhead (`C`), deslocando para dentro
 * nas extremidades e usando toda a mídia disponível se for menor que 30 s (Spec §6.3).
 */
export function createClipAroundPlayhead(
  playheadMs: number,
  minMs: number,
  maxMs: number,
  targetDurationMs = DEFAULT_CLIP_SELECTION_MS
): [number, number] {
  const safeMin = Math.max(0, Math.round(minMs));
  const safeMax = Math.max(safeMin, Math.round(maxMs));
  const available = safeMax - safeMin;
  if (available <= 0) {
    return [safeMin, safeMin];
  }
  if (available <= targetDurationMs) {
    return [safeMin, safeMax];
  }

  const clampedPlayhead = clamp(Math.round(playheadMs), safeMin, safeMax);
  const half = Math.floor(targetDurationMs / 2);
  let inMs = clampedPlayhead - half;
  let outMs = inMs + targetDurationMs;

  if (inMs < safeMin) {
    inMs = safeMin;
    outMs = safeMin + targetDurationMs;
  } else if (outMs > safeMax) {
    outMs = safeMax;
    inMs = safeMax - targetDurationMs;
  }
  return [inMs, outMs];
}

export function applyTrimInDrag(
  proposedInMs: number,
  currentOutMs: number,
  minMs: number,
  maxMs: number,
  minDurationMs = MIN_TRIM_DURATION_MS
): [number, number] {
  const safeOut = clamp(Math.round(currentOutMs), minMs, maxMs);
  const available = maxMs - minMs;
  const effectiveMinDur = available >= minDurationMs ? minDurationMs : Math.min(1, available);
  const maxAllowedIn = Math.max(minMs, safeOut - effectiveMinDur);
  const nextIn = clamp(Math.round(proposedInMs), minMs, maxAllowedIn);
  return [nextIn, safeOut];
}

export function applyTrimOutDrag(
  currentInMs: number,
  proposedOutMs: number,
  minMs: number,
  maxMs: number,
  minDurationMs = MIN_TRIM_DURATION_MS
): [number, number] {
  const safeIn = clamp(Math.round(currentInMs), minMs, maxMs);
  const available = maxMs - minMs;
  const effectiveMinDur = available >= minDurationMs ? minDurationMs : Math.min(1, available);
  const minAllowedOut = Math.min(maxMs, safeIn + effectiveMinDur);
  const nextOut = clamp(Math.round(proposedOutMs), minAllowedOut, maxMs);
  return [safeIn, nextOut];
}

export function applyTrimRangeShift(
  deltaMs: number,
  currentInMs: number,
  currentOutMs: number,
  minMs: number,
  maxMs: number
): [number, number] {
  const span = Math.max(0, currentOutMs - currentInMs);
  if (span >= maxMs - minMs) {
    return [minMs, maxMs];
  }
  const shiftedIn = clamp(Math.round(currentInMs + deltaMs), minMs, maxMs - span);
  return [shiftedIn, shiftedIn + span];
}

/**
 * Calcula áreas de acerto independentes (>= 16 px) sem sobreposição para as alças In/Out,
 * mesmo quando a seleção é visualmente estreita (portado de `tests/timeline_editor.rs`).
 */
export function computeTrimHandleHitboxes(
  inPx: number,
  outPx: number,
  minHitPx = MIN_TRIM_HANDLE_HIT_PX
): [[number, number], [number, number]] {
  const half = minHitPx / 2;
  const mid = (inPx + outPx) / 2;

  let inRight = Math.min(inPx + half, mid);
  let inLeft = inRight - minHitPx;
  if (inLeft > inPx - half) {
    inLeft = inPx - half;
    inRight = inLeft + minHitPx;
  }

  let outLeft = Math.max(outPx - half, mid);
  let outRight = outLeft + minHitPx;
  if (outRight < outPx + half) {
    outRight = outPx + half;
    outLeft = outRight - minHitPx;
  }

  if (inRight > outLeft) {
    inRight = mid;
    inLeft = inRight - minHitPx;
    outLeft = mid;
    outRight = outLeft + minHitPx;
  }

  return [
    [inLeft, inRight],
    [outLeft, outRight],
  ];
}

export function computeFitZoomMsPerPx(
  totalVisualMs: number,
  viewportWidthPx: number
): number {
  return Math.max(1,totalVisualMs) / Math.max(1,viewportWidthPx);
}

/**
 * Zoom ancorado no tempo visual sob o cursor (Spec §6.3):
 * `origem = tempo_âncora - x_cursor × nova_escala`, limitado à sessão.
 */
export function zoomAroundAnchorPx(
  currentMsPerPx: number,
  currentScrollMs: number,
  totalVisualMs: number,
  viewportWidthPx: number,
  anchorPx: number,
  scaleFactor: number
): { msPerPx: number; scrollMs: number } {
  const width = Math.max(1, viewportWidthPx);
  const clampedAnchorPx = clamp(anchorPx, 0, width);
  const anchorTimeMs = currentScrollMs + clampedAnchorPx * currentMsPerPx;

  const nextMsPerPx = clamp(
    currentMsPerPx * scaleFactor,
    MIN_ZOOM_MS_PER_PX,
    MAX_ZOOM_MS_PER_PX
  );
  const visibleDurationMs = width * nextMsPerPx;
  const maxScrollMs = Math.max(0, totalVisualMs - visibleDurationMs);
  const nextScrollMs = clamp(
    Math.round(anchorTimeMs - clampedAnchorPx * nextMsPerPx),
    0,
    Math.round(maxScrollMs)
  );

  return { msPerPx: nextMsPerPx, scrollMs: nextScrollMs };
}

export function panViewportMs(
  currentScrollMs: number,
  deltaMs: number,
  totalVisualMs: number,
  viewportWidthPx: number,
  msPerPx: number
): number {
  const visibleDurationMs = Math.max(1, viewportWidthPx) * msPerPx;
  const maxScrollMs = Math.max(0, totalVisualMs - visibleDurationMs);
  return clamp(Math.round(currentScrollMs + deltaMs), 0, Math.round(maxScrollMs));
}

export interface RulerTick {
  visualMs: number;
  label: string;
  major: boolean;
}

const NICE_STEP_MS = [
  1_000, 2_000, 5_000, 10_000, 15_000, 30_000, 60_000, 120_000, 300_000, 600_000, 900_000,
];

export function computeRulerTicks(
  viewStartMs: number,
  viewEndMs: number,
  viewportWidthPx: number
): RulerTick[] {
  const span = Math.max(1, viewEndMs - viewStartMs);
  const minPxPerMajor = 84;
  const targetMajorCount = Math.max(2, Math.floor(viewportWidthPx / minPxPerMajor));
  const rawStep = span / targetMajorCount;
  const majorStep =
    NICE_STEP_MS.find((s) => s >= rawStep) ?? NICE_STEP_MS[NICE_STEP_MS.length - 1];

  const firstTick = Math.ceil(viewStartMs / majorStep) * majorStep;
  const ticks: RulerTick[] = [];
  for (let t = firstTick; t <= viewEndMs; t += majorStep) {
    ticks.push({
      visualMs: t,
      label: formatTimelineClock(t, false),
      major: true,
    });
  }
  return ticks;
}

export function thumbnailCellWidth(heightPx: number): number {
  return Math.max(1, Math.round(heightPx * 16 / 9));
}

export interface NearestThumbnailMatch {
  item: ThumbnailItemDto;
  signedDeltaMs: number;
  absDeltaMs: number;
}

export function findNearestThumbnailWithin(
  thumbnails: readonly ThumbnailItemDto[],
  targetOriginalMs: number,
  maxDistanceMs: number
): NearestThumbnailMatch | null {
  if (thumbnails.length === 0) return null;

  let lo = 0;
  let hi = thumbnails.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    const ts = parseDecimalMs(thumbnails[mid].timestampMs);
    if (ts < targetOriginalMs) lo = mid + 1;
    else hi = mid;
  }

  let best: NearestThumbnailMatch | null = null;
  for (const idx of [lo - 1, lo, lo + 1]) {
    if (idx < 0 || idx >= thumbnails.length) continue;
    const item = thumbnails[idx];
    const ts = parseDecimalMs(item.timestampMs);
    const signedDeltaMs = targetOriginalMs - ts;
    const absDeltaMs = Math.abs(signedDeltaMs);
    if (absDeltaMs <= maxDistanceMs) {
      if (!best || absDeltaMs < best.absDeltaMs) {
        best = { item, signedDeltaMs, absDeltaMs };
      }
    }
  }
  return best;
}

export interface SampledThumbnailCell {
  cellIndex: number;
  centerVisualMs: number;
  centerOriginalMs: number;
  thumbnail: ThumbnailItemDto | null;
  resolvedUrl: string | null;
}

/**
 * Amostra de 1 a 64 células sobre o intervalo visível:
 * - converte centro visual -> tempo original do run;
 * - seleciona miniatura mais próxima dentro da tolerância da célula;
 * - deduplica por ID (nunca repete a última imagem para preencher lacuna);
 * - retorna `thumbnail: null` em lacunas para marcador neutro.
 */
export function sampleVisibleThumbnailCells(
  axis: VisualAxisState,
  sortedThumbnails: readonly ThumbnailItemDto[],
  viewStartMs: number,
  viewEndMs: number,
  cellCount: number
): SampledThumbnailCell[] {
  const count = clamp(Math.round(cellCount), MIN_THUMB_CELLS, MAX_THUMB_CELLS);
  const visibleSpan = Math.max(1, viewEndMs - viewStartMs);
  const cellWidthMs = visibleSpan / count;
  const maxToleranceMs = Math.max(2_500, Math.round(cellWidthMs * 0.75));
  const usedIds = new Set<string>();
  const minAvailMs = Math.round(axis.minVisualTimeSec * 1000);
  const maxAvailMs = Math.round(axis.maxVisualTimeSec * 1000);

  const cells: SampledThumbnailCell[] = [];
  for (let i = 0; i < count; i += 1) {
    const centerVisualMs = Math.round(viewStartMs + (i + 0.5) * cellWidthMs);
    if (centerVisualMs < minAvailMs || centerVisualMs > maxAvailMs) {
      cells.push({
        cellIndex: i,
        centerVisualMs,
        centerOriginalMs: 0,
        thumbnail: null,
        resolvedUrl: null,
      });
      continue;
    }

    const centerOriginalMs = visualMsToOriginalMs(axis, centerVisualMs, "playhead");
    const match = findNearestThumbnailWithin(
      sortedThumbnails,
      centerOriginalMs,
      maxToleranceMs
    );

    if (match && !usedIds.has(match.item.thumbnailId)) {
      usedIds.add(match.item.thumbnailId);
      let resolvedUrl: string | null = null;
      try {
        resolvedUrl = resolveMediaUrl(match.item.url);
      } catch {
        resolvedUrl = null;
      }
      cells.push({
        cellIndex: i,
        centerVisualMs,
        centerOriginalMs,
        thumbnail: resolvedUrl ? match.item : null,
        resolvedUrl,
      });
    } else {
      cells.push({
        cellIndex: i,
        centerVisualMs,
        centerOriginalMs,
        thumbnail: null,
        resolvedUrl: null,
      });
    }
  }

  return cells;
}

export function pendingRecordingMs(active: boolean, endUtcMs: number, now: number) {
  return active && endUtcMs > 0 ? clamp(now - endUtcMs, 0, 1999) : 0;
}

// Grade ancorada na sessão. O recorte não altera a largura das imagens.
export function thumbnailSpans(axis: VisualAxisState, items: readonly ThumbnailItemDto[],
  start: number, end: number, msPerPx: number, heightPx: number) {
  const origin = Math.round(axis.minVisualTimeSec * 1000);
  const sealed = Math.min(end, Math.round(axis.maxVisualTimeSec * 1000));
  const widthPx = thumbnailCellWidth(heightPx);
  const step = msPerPx * widthPx;
  const cells: Array<{left: number; right: number; widthPx: number; thumbnail: ThumbnailItemDto; resolvedUrl: string}> = [];
  if (!(step > 0) || sealed <= Math.max(start, origin)) return cells;
  const sorted = items.filter(item => item.sessionId === axis.sessionId);
  const first = Math.max(0, Math.floor((start - origin) / step));
  for (let i = first; origin + i * step < sealed; i++) {
    const left = origin + i * step;
    const right = Math.min(sealed, left + step);
    const center = (Math.max(start, left) + right) / 2;
    const target = visualMsToOriginalMs(axis, center, "playhead");
    const match = findNearestThumbnailWithin(sorted, target, Infinity);
    if (!match) break;
    try {
      cells.push({ left, right, widthPx, thumbnail: match.item, resolvedUrl: resolveMediaUrl(match.item.url) });
    } catch { continue; }
  }
  return cells;
}

export interface ThumbnailLruEntry {
  thumbnailId: string;
  url: string;
  width: number;
  height: number;
  estimatedDecodedBytes: number;
  blob?: Promise<Blob>;
}

/**
 * Cache LRU da UI para referências de miniaturas com teto estrito duplo (Spec §6.3):
 * **128 itens ou 32 MiB** (`width × height × 4`), o que vier primeiro.
 */
export class ThumbnailUiLruCache {
  private readonly maxItems: number;
  private readonly maxBytes: number;
  private readonly entries = new Map<string, ThumbnailLruEntry>();
  private totalBytes = 0;

  constructor(maxItems = THUMB_LRU_MAX_ITEMS, maxBytes = THUMB_LRU_MAX_BYTES) {
    this.maxItems = Math.max(1, maxItems);
    this.maxBytes = Math.max(4, maxBytes);
  }

  static estimateDecodedBytes(width: number, height: number): number {
    return Math.max(0, Math.round(width)) * Math.max(0, Math.round(height)) * 4;
  }

  touch(
    thumbnailId: string,
    url: string,
    width: number,
    height: number
  ): ThumbnailLruEntry[] {
    const evicted: ThumbnailLruEntry[] = [];
    const existing = this.entries.get(thumbnailId);
    if (existing && (existing.url !== url || existing.width !== width || existing.height !== height)) {
      this.evict(thumbnailId);
      evicted.push(existing);
    } else if (existing) {
      // Promove para MRU (fim do Map).
      this.entries.delete(thumbnailId);
      this.entries.set(thumbnailId, existing);
      return evicted;
    }

    const estimatedDecodedBytes = ThumbnailUiLruCache.estimateDecodedBytes(width, height);
    const entry: ThumbnailLruEntry = {
      thumbnailId,
      url,
      width,
      height,
      estimatedDecodedBytes,
    };

    // Se um único item ultrapassar o teto de bytes, ainda evitamos crescer acima do teto.
    if (estimatedDecodedBytes > this.maxBytes) {
      return evicted;
    }

    this.entries.set(thumbnailId, entry);
    this.totalBytes += estimatedDecodedBytes;

    while (this.entries.size > this.maxItems || this.totalBytes > this.maxBytes) {
      const oldestKey = this.entries.keys().next().value;
      if (oldestKey === undefined) break;
      const oldest = this.entries.get(oldestKey)!;
      this.entries.delete(oldestKey);
      this.totalBytes = Math.max(0, this.totalBytes - oldest.estimatedDecodedBytes);
      evicted.push(oldest);
    }

    return evicted;
  }

  // O protocolo local usa no-store. Compartilhe até requisições ainda em voo.
  load(item: ThumbnailItemDto, url: string): Promise<Blob> {
    this.touch(item.thumbnailId, url, item.width, item.height);
    const entry = this.get(item.thumbnailId);
    if (!entry) return Promise.reject(new Error("Miniatura excede o limite"));
    entry.blob ??= fetch(url).then(response => {
      if (!response.ok) throw new Error("Miniatura indisponível");
      return response.blob();
    }).catch(error => {
      delete entry.blob;
      throw error;
    });
    return entry.blob;
  }

  get(thumbnailId: string): ThumbnailLruEntry | undefined {
    const item = this.entries.get(thumbnailId);
    if (!item) return undefined;
    this.entries.delete(thumbnailId);
    this.entries.set(thumbnailId, item);
    return item;
  }

  has(thumbnailId: string): boolean {
    return this.entries.has(thumbnailId);
  }

  evict(thumbnailId: string): boolean {
    const item = this.entries.get(thumbnailId);
    if (!item) return false;
    this.entries.delete(thumbnailId);
    this.totalBytes = Math.max(0, this.totalBytes - item.estimatedDecodedBytes);
    return true;
  }

  retainOnly(activeIds: ReadonlySet<string>): ThumbnailLruEntry[] {
    const evicted: ThumbnailLruEntry[] = [];
    for (const [id, entry] of Array.from(this.entries.entries())) {
      if (!activeIds.has(id)) {
        this.entries.delete(id);
        this.totalBytes = Math.max(0, this.totalBytes - entry.estimatedDecodedBytes);
        evicted.push(entry);
      }
    }
    return evicted;
  }

  clear(): void {
    this.entries.clear();
    this.totalBytes = 0;
  }

  get size(): number {
    return this.entries.size;
  }

  get decodedBytes(): number {
    return this.totalBytes;
  }

  lruToMruIds(): string[] {
    return Array.from(this.entries.keys());
  }
}

export interface LocalSizeSegmentLike {
  sessionId?: string;
  startMs: number | string;
  endMs: number | string;
  sizeBytes: number | string;
}

/**
 * Estimativa instantânea em RAM sem tocar disco nem reservar pins (Spec §6.3):
 * `sum(size_bytes × duração_intersectada / duração_segmento)`.
 */
export function estimateSelectionBytesLocal(
  segments: readonly LocalSizeSegmentLike[],
  sessionId: string | null,
  inOriginalMs: number,
  outOriginalMs: number
): number | null {
  if (outOriginalMs <= inOriginalMs) return null;

  let total = 0;
  let matched = false;
  for (const seg of segments) {
    if (sessionId !== null && seg.sessionId !== undefined && seg.sessionId !== sessionId) {
      continue;
    }
    const segStart = typeof seg.startMs === "number" ? seg.startMs : parseDecimalMs(seg.startMs);
    const segEnd = typeof seg.endMs === "number" ? seg.endMs : parseDecimalMs(seg.endMs);
    const segDur = segEnd - segStart;
    if (segDur <= 0) continue;

    const interStart = Math.max(segStart, inOriginalMs);
    const interEnd = Math.min(segEnd, outOriginalMs);
    if (interEnd <= interStart) continue;

    const sizeBytes =
      typeof seg.sizeBytes === "number" ? seg.sizeBytes : Number(parseDecimalBigInt(seg.sizeBytes));
    const interDur = interEnd - interStart;
    total += (sizeBytes * interDur) / segDur;
    matched = true;
  }

  return matched ? Math.round(total) : null;
}

export interface SelectionPauseAnalysis {
  runCount: number;
  deliberatePauseCount: number;
  lossOrDeviceBreakCount: number;
  compactedPauseMs: number;
  recommendedStrategy: MultiRunStrategyName;
  requiresSplitFallback: boolean;
  /** Estimativa previsível do ajuste de início ao IDR anterior (fronteira do segmento). */
  predictedIdrOffsetMs: number;
}

const UNPLANNED_BREAK_REASONS = new Set(["loss", "device", "protected", "space"]);

export function analyzeSelectionPauses(
  segments: readonly Pick<TimelineSegmentDto, "sessionId" | "runNo" | "breakReason" | "startMs" | "endMs">[],
  sessionId: string,
  inOriginalMs: number,
  outOriginalMs: number
): SelectionPauseAnalysis {
  const intersected = segments
    .filter((s) => {
      if (s.sessionId !== sessionId) return false;
      const start = parseDecimalMs(s.startMs);
      const end = parseDecimalMs(s.endMs);
      return end > inOriginalMs && start < outOriginalMs;
    })
    .sort((a, b) => parseDecimalMs(a.startMs) - parseDecimalMs(b.startMs));

  if (intersected.length === 0) {
    return {
      runCount: 0,
      deliberatePauseCount: 0,
      lossOrDeviceBreakCount: 0,
      compactedPauseMs: 0,
      recommendedStrategy: "compact",
      requiresSplitFallback: false,
      predictedIdrOffsetMs: 0,
    };
  }

  const firstSegStart = parseDecimalMs(intersected[0].startMs);
  const predictedIdrOffsetMs = Math.max(0, inOriginalMs - firstSegStart);

  let runCount = 1;
  let deliberatePauseCount = 0;
  let lossOrDeviceBreakCount = 0;
  let compactedPauseMs = 0;

  let prevRunNo = intersected[0].runNo;
  let prevEndMs = parseDecimalMs(intersected[0].endMs);

  for (let i = 1; i < intersected.length; i += 1) {
    const seg = intersected[i];
    const startMs = parseDecimalMs(seg.startMs);
    const endMs = parseDecimalMs(seg.endMs);
    if (seg.runNo !== prevRunNo) {
      runCount += 1;
      const gapMs = Math.max(0, startMs - prevEndMs);
      const reason = (seg.breakReason || "").toLowerCase();
      if (UNPLANNED_BREAK_REASONS.has(reason)) {
        lossOrDeviceBreakCount += 1;
      } else {
        deliberatePauseCount += 1;
        compactedPauseMs += gapMs;
      }
      prevRunNo = seg.runNo;
    }
    if (endMs > prevEndMs) {
      prevEndMs = endMs;
    }
  }

  const requiresSplitFallback = lossOrDeviceBreakCount > 0;
  return {
    runCount,
    deliberatePauseCount,
    lossOrDeviceBreakCount,
    compactedPauseMs,
    recommendedStrategy: requiresSplitFallback ? "split_by_run_no" : "compact",
    requiresSplitFallback,
    predictedIdrOffsetMs,
  };
}

export interface TimelineSessionSummary {
  sessionId: string;
  gameDisplayName: string;
  exeKey: string;
  gameColorRgb: number;
  sessionState: string;
  startedUtcMs: number;
  endedUtcMs: number;
  totalRecordedMs: number;
  segmentCount: number;
  width: number;
  height: number;
}

export function groupTimelineSessions(
  entries: readonly TimelineSegmentDto[]
): TimelineSessionSummary[] {
  const bySession = new Map<string, TimelineSessionSummary>();

  for (const e of entries) {
    const startUtc = parseDecimalMs(e.startUtcMs);
    const endUtc = parseDecimalMs(e.endUtcMs);
    const dur = Math.max(0, parseDecimalMs(e.endMs) - parseDecimalMs(e.startMs));

    const existing = bySession.get(e.sessionId);
    if (existing) {
      existing.startedUtcMs = Math.min(existing.startedUtcMs, startUtc);
      existing.endedUtcMs = Math.max(existing.endedUtcMs, endUtc);
      existing.totalRecordedMs += dur;
      existing.segmentCount += 1;
      existing.sessionState = e.sessionState;
    } else {
      bySession.set(e.sessionId, {
        sessionId: e.sessionId,
        gameDisplayName: e.gameDisplayName,
        exeKey: e.exeKey,
        gameColorRgb: e.gameColorRgb,
        sessionState: e.sessionState,
        startedUtcMs: startUtc,
        endedUtcMs: endUtc,
        totalRecordedMs: dur,
        segmentCount: 1,
        width: e.width,
        height: e.height,
      });
    }
  }

  return Array.from(bySession.values()).sort((a, b) => b.endedUtcMs - a.endedUtcMs);
}

export function isEditableKeyboardTarget(target: EventTarget | null): boolean {
  if (!target || typeof target !== "object") return false;
  const el = target as {
    tagName?: string;
    isContentEditable?: boolean;
    getAttribute?: (name: string) => string | null;
  };
  const tag = (el.tagName ?? "").toUpperCase();
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || tag === "BUTTON") {
    return true;
  }
  if (el.isContentEditable) return true;
  const role = el.getAttribute?.("role")?.toLowerCase();
  if (role === "textbox" || role === "combobox" || role === "slider") {
    return true;
  }
  return false;
}
