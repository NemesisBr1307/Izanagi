import {
  parseDecimalBigInt,
  type PlaybackManifestDto,
  type PlaybackSegmentDto,
} from "../bridge/types";

export const TICKS_PER_SECOND = 90_000n;
export const TICKS_PER_MS = 90n;
export const AUDIO_SAMPLE_RATE = 48_000;
export const V1_DEFAULT_AAC_PRIMING_SAMPLES = 1024;
/** Pequeno epsilon positivo (1 µs) para evitar que o primeiro IDR caia em timestamp negativo por arredondamento IEEE-754. */
const IDR_NEGATIVE_ROUNDING_GUARD_SEC = 1e-6;

export type PrimingSource = "manifest" | "v1_fallback_1024" | "indeterminate";

export interface AxisRun {
  runNo: number;
  /** Âncora original V0 em ticks de 90 kHz — nunca recuada pelo FIFO. */
  v0Ticks90k: bigint;
  /** Fim atual V1 em ticks de 90 kHz. */
  v1Ticks90k: bigint;
  /** Base acumulada B no eixo visual em ticks de 90 kHz — estável sob FIFO. */
  baseVisualTicks90k: bigint;
  /** Se verdadeiro, run ainda está aberto em gravação (appendWindowEnd permanece Infinity). */
  isOpen: boolean;
  breakReason: string;
  metadataVersion: number;
  primingSamples: number;
  primingSource: PrimingSource;
}

export interface AxisSegment {
  segmentId: string;
  seq: number;
  runNo: number;
  breakReason: string;
  startMs: number;
  endMs: number;
  startTicks90k: bigint;
  endTicks90k: bigint;
  visualStartTicks90k: bigint;
  visualEndTicks90k: bigint;
  visualStartSec: number;
  visualEndSec: number;
  sizeBytes: number;
  sourceMask: number;
  audioTrimEndSamples: number;
  videoUrl: string;
  audioUrl: string;
}

export interface AxisPauseMarker {
  visualMs: number;
  visualSec: number;
  prevRunNo: number;
  nextRunNo: number;
  prevRunEndMs: number;
  nextRunStartMs: number;
  realPauseMs: number;
  breakReason: string;
}

export interface RunMseOffsets {
  offsetVideoSec: number;
  offsetAudioSec: number;
  /** Aplicado exclusivamente ao SourceBuffer de áudio (nunca ao vídeo). */
  audioAppendWindowStartSec: number;
  /** `Infinity` enquanto o run estiver aberto em gravação. */
  audioAppendWindowEndSec: number;
}

export interface VisualAxisState {
  storageGeneration: string;
  sessionId: string;
  configHash: string;
  videoCodec: string;
  audioCodec: string;
  sessionState: string;
  /** Todos os runs já ancorados nesta instância de MediaSource (não encolhem no FIFO). */
  runs: AxisRun[];
  /** Segmentos `ready` atualmente presentes no índice. */
  segments: AxisSegment[];
  /** Pausas entre runs adjacentes (comprimidas em `||`). */
  pauses: AxisPauseMarker[];
  /** Início mínimo reproduzível (avança apenas no FIFO; nunca recua). */
  minVisualTicks90k: bigint;
  /** Fim selado atual em ticks de 90 kHz. */
  maxVisualTicks90k: bigint;
  minVisualTimeSec: number;
  maxVisualTimeSec: number;
  /** Aviso quando algum run tem priming estimado (v1) ou origem indeterminada. */
  primingNotices: string[];
}

export interface AxisReconcileResult {
  axis: VisualAxisState;
  requiresMediaSourceRebuild: boolean;
  rebuildReason: string | null;
  /** Se > null, o player deve enfileirar `SourceBuffer.remove(0, evictBeforeSec)` sem recriar o MediaSource. */
  evictBeforeSec: number | null;
}

export function ticks90kToSec(ticks: bigint): number {
  return Number(ticks) / 90_000;
}

export function ticks90kToMs(ticks: bigint): number {
  return Number(ticks / TICKS_PER_MS);
}

export function msToTicks90k(ms: number): bigint {
  if (!Number.isFinite(ms) || ms <= 0) return 0n;
  return BigInt(Math.round(ms)) * TICKS_PER_MS;
}

function resolvePriming(
  rawPrimingSamples: number,
  metadataVersion: number
): { primingSamples: number; primingSource: PrimingSource } {
  if (rawPrimingSamples > 0) {
    return { primingSamples: rawPrimingSamples, primingSource: "manifest" };
  }
  // Fallback de 1.024 amostras APENAS quando identificado o encoder v1 conhecido (Spec §5.3).
  if (metadataVersion === 1) {
    return {
      primingSamples: V1_DEFAULT_AAC_PRIMING_SAMPLES,
      primingSource: "v1_fallback_1024",
    };
  }
  return {
    primingSamples: 0,
    primingSource: "indeterminate",
  };
}

/**
 * Calcula offsets exatos para os dois `SourceBuffer`s em um run (Spec §5.3):
 * - `offset_video = B - V0 / 90000` (protegido contra arredondamento negativo do 1º IDR)
 * - `offset_audio = offset_video - priming_do_run / 48000`
 * - `appendWindowStart/End` EXCLUSIVO do áudio (`Infinity` enquanto run aberto).
 */
export function computeRunOffsets(run: AxisRun): RunMseOffsets {
  const diffTicks = run.baseVisualTicks90k - run.v0Ticks90k;
  let offsetVideoSec = Number(diffTicks) / 90_000;
  const v0Sec = Number(run.v0Ticks90k) / 90_000;

  if (run.baseVisualTicks90k === 0n && v0Sec + offsetVideoSec < 0) {
    offsetVideoSec = -v0Sec + IDR_NEGATIVE_ROUNDING_GUARD_SEC;
  }

  const offsetAudioSec = offsetVideoSec - run.primingSamples / AUDIO_SAMPLE_RATE;
  const audioAppendWindowStartSec = ticks90kToSec(run.baseVisualTicks90k);
  const runDurationTicks =
    run.v1Ticks90k > run.v0Ticks90k ? run.v1Ticks90k - run.v0Ticks90k : 0n;
  const audioAppendWindowEndSec = run.isOpen
    ? Number.POSITIVE_INFINITY
    : ticks90kToSec(run.baseVisualTicks90k + runDurationTicks);

  return {
    offsetVideoSec,
    offsetAudioSec,
    audioAppendWindowStartSec,
    audioAppendWindowEndSec,
  };
}

function buildRunMapFromManifest(
  manifest: PlaybackManifestDto,
  prevAxis: VisualAxisState | null
): AxisRun[] {
  const prevByRun = new Map<number, AxisRun>();
  if (prevAxis) {
    for (const r of prevAxis.runs) {
      prevByRun.set(r.runNo, r);
    }
  }

  const manifestRuns = [...manifest.runs].sort((a, b) => a.runNo - b.runNo);
  const lastManifestRunNo =
    manifestRuns.length > 0 ? manifestRuns[manifestRuns.length - 1].runNo : -1;
  const isSessionRecording = (manifest.sessionState ?? "").toLowerCase() === "recording";

  // Preserva todos os runs já ancorados (mesmo se totalmente expirados no prefixo FIFO)
  // para que a base acumulada B dos runs seguintes jamais recue.
  const allRunNos = new Set<number>();
  for (const r of prevAxis?.runs ?? []) allRunNos.add(r.runNo);
  for (const r of manifestRuns) allRunNos.add(r.runNo);
  const sortedRunNos = Array.from(allRunNos).sort((a, b) => a - b);

  const manifestRunByNo = new Map(manifestRuns.map((r) => [r.runNo, r]));
  const result: AxisRun[] = [];
  let cursorBaseTicks = 0n;

  for (const runNo of sortedRunNos) {
    const prev = prevByRun.get(runNo);
    const cur = manifestRunByNo.get(runNo);

    if (prev) {
      // Mantém B e V0 imutáveis! Atualiza apenas V1 se o run cresceu e o estado aberto/fechado.
      const curEndTicks = cur
        ? parseDecimalBigInt(cur.endMs, 0n) * TICKS_PER_MS
        : prev.v1Ticks90k;
      const v1Ticks90k = curEndTicks > prev.v1Ticks90k ? curEndTicks : prev.v1Ticks90k;
      // Nunca sobrescreve priming já conhecido com 0 posterior.
      let primingSamples = prev.primingSamples;
      let primingSource = prev.primingSource;
      if (cur && cur.primingSamples > 0 && prev.primingSource !== "manifest") {
        primingSamples = cur.primingSamples;
        primingSource = "manifest";
      }

      const isOpen = isSessionRecording && runNo === lastManifestRunNo && cur !== undefined;
      const run: AxisRun = {
        ...prev,
        v1Ticks90k,
        isOpen,
        primingSamples,
        primingSource,
      };
      result.push(run);
      const dur = run.v1Ticks90k > run.v0Ticks90k ? run.v1Ticks90k - run.v0Ticks90k : 0n;
      cursorBaseTicks = run.baseVisualTicks90k + dur;
    } else if (cur) {
      const v0Ticks90k = parseDecimalBigInt(cur.startMs, 0n) * TICKS_PER_MS;
      const rawV1 = parseDecimalBigInt(cur.endMs, 0n) * TICKS_PER_MS;
      const v1Ticks90k = rawV1 >= v0Ticks90k ? rawV1 : v0Ticks90k;
      const metaVersion = cur.metadataVersion ?? 1;
      const { primingSamples, primingSource } = resolvePriming(
        cur.primingSamples,
        metaVersion
      );
      const isOpen = isSessionRecording && runNo === lastManifestRunNo;
      const run: AxisRun = {
        runNo,
        v0Ticks90k,
        v1Ticks90k,
        baseVisualTicks90k: cursorBaseTicks,
        isOpen,
        breakReason: cur.breakReason ?? "initial",
        metadataVersion: metaVersion,
        primingSamples,
        primingSource,
      };
      result.push(run);
      cursorBaseTicks += v1Ticks90k - v0Ticks90k;
    }
  }

  return result;
}

/**
 * Reconcilia o eixo visual com um manifesto (inicial ou atualizado após FIFO / novo segmento).
 * Só solicita recriação do `MediaSource` em troca de sessão, troca de geração, mudança de
 * configuração/codecs. Rotação FIFO no prefixo avança apenas `minVisualTimeSec`.
 */
export function reconcileAxisWithManifest(
  prevAxis: VisualAxisState | null,
  manifest: PlaybackManifestDto
): AxisReconcileResult {
  const nextConfigHash = manifest.configHash ?? "";
  let requiresMediaSourceRebuild = false;
  let rebuildReason: string | null = null;

  if (prevAxis) {
    if (prevAxis.sessionId !== manifest.sessionId) {
      requiresMediaSourceRebuild = true;
      rebuildReason = "troca de sessão";
    } else if (prevAxis.storageGeneration !== manifest.storageGeneration) {
      requiresMediaSourceRebuild = true;
      rebuildReason = "mudança de geração do armazenamento";
    } else if (
      prevAxis.configHash &&
      nextConfigHash &&
      prevAxis.configHash !== nextConfigHash
    ) {
      requiresMediaSourceRebuild = true;
      rebuildReason = "alteração de configuração de mídia";
    } else if (
      prevAxis.videoCodec !== manifest.videoCodec ||
      prevAxis.audioCodec !== manifest.audioCodec
    ) {
      requiresMediaSourceRebuild = true;
      rebuildReason = "alteração de codecs";
    }
  }

  const baseAxis = requiresMediaSourceRebuild ? null : prevAxis;
  const runs = buildRunMapFromManifest(manifest, baseAxis);
  const runByNo = new Map(runs.map((r) => [r.runNo, r]));

  const sortedSegments: PlaybackSegmentDto[] = [...manifest.segments].sort((a, b) =>
    a.seq !== b.seq ? a.seq - b.seq : Number(parseDecimalBigInt(a.segmentId) - parseDecimalBigInt(b.segmentId))
  );

  const segments: AxisSegment[] = [];
  for (const seg of sortedSegments) {
    const run = runByNo.get(seg.runNo);
    if (!run) continue;
    const startTicks90k = parseDecimalBigInt(seg.startMs, 0n) * TICKS_PER_MS;
    const endTicks90k = parseDecimalBigInt(seg.endMs, 0n) * TICKS_PER_MS;
    const relStart = startTicks90k > run.v0Ticks90k ? startTicks90k - run.v0Ticks90k : 0n;
    const relEnd = endTicks90k > run.v0Ticks90k ? endTicks90k - run.v0Ticks90k : relStart;
    const visualStartTicks90k = run.baseVisualTicks90k + relStart;
    const visualEndTicks90k = run.baseVisualTicks90k + relEnd;

    segments.push({
      segmentId: seg.segmentId,
      seq: seg.seq,
      runNo: seg.runNo,
      breakReason: seg.breakReason ?? run.breakReason,
      startMs: ticks90kToMs(startTicks90k),
      endMs: ticks90kToMs(endTicks90k),
      startTicks90k,
      endTicks90k,
      visualStartTicks90k,
      visualEndTicks90k,
      visualStartSec: ticks90kToSec(visualStartTicks90k),
      visualEndSec: ticks90kToSec(visualEndTicks90k),
      sizeBytes: Number(parseDecimalBigInt(seg.sizeBytes, 0n)),
      sourceMask: seg.sourceMask,
      audioTrimEndSamples: seg.audioTrimEndSamples ?? 0,
      videoUrl: seg.videoUrl,
      audioUrl: seg.audioUrl,
    });
  }

  let minVisualTicks90k = baseAxis?.minVisualTicks90k ?? 0n;
  let maxVisualTicks90k = baseAxis?.maxVisualTicks90k ?? 0n;

  if (segments.length > 0) {
    const firstSegVis = segments[0].visualStartTicks90k;
    const lastSegVis = segments[segments.length - 1].visualEndTicks90k;
    if (baseAxis === null || firstSegVis > minVisualTicks90k) {
      minVisualTicks90k = firstSegVis;
    }
    if (lastSegVis > maxVisualTicks90k) {
      maxVisualTicks90k = lastSegVis;
    }
    if (minVisualTicks90k > maxVisualTicks90k) {
      maxVisualTicks90k = minVisualTicks90k;
    }
  }

  const pauses: AxisPauseMarker[] = [];
  for (let i = 1; i < runs.length; i += 1) {
    const prev = runs[i - 1];
    const next = runs[i];
    if (next.baseVisualTicks90k <= minVisualTicks90k) {
      continue;
    }
    const prevEndMs = ticks90kToMs(prev.v1Ticks90k);
    const nextStartMs = ticks90kToMs(next.v0Ticks90k);
    const realPauseMs = Math.max(0, nextStartMs - prevEndMs);
    pauses.push({
      visualMs: ticks90kToMs(next.baseVisualTicks90k),
      visualSec: ticks90kToSec(next.baseVisualTicks90k),
      prevRunNo: prev.runNo,
      nextRunNo: next.runNo,
      prevRunEndMs: prevEndMs,
      nextRunStartMs: nextStartMs,
      realPauseMs,
      breakReason: next.breakReason,
    });
  }

  const primingNotices: string[] = [];
  if (runs.some((r) => r.primingSource === "v1_fallback_1024")) {
    primingNotices.push(
      "Priming AAC estimado em 1.024 amostras para segmento legado v1 (sem metadado explícito)."
    );
  }
  if (runs.some((r) => r.primingSource === "indeterminate")) {
    primingNotices.push(
      "Priming AAC de origem indeterminada em um trecho; sincronia de áudio pode variar alguns milissegundos."
    );
  }

  const evictBeforeSec =
    baseAxis !== null && minVisualTicks90k > baseAxis.minVisualTicks90k
      ? ticks90kToSec(minVisualTicks90k)
      : null;

  const axis: VisualAxisState = {
    storageGeneration: manifest.storageGeneration,
    sessionId: manifest.sessionId,
    configHash: nextConfigHash,
    videoCodec: manifest.videoCodec,
    audioCodec: manifest.audioCodec,
    sessionState: manifest.sessionState ?? "closed",
    runs,
    segments,
    pauses,
    minVisualTicks90k,
    maxVisualTicks90k,
    minVisualTimeSec: ticks90kToSec(minVisualTicks90k),
    maxVisualTimeSec: ticks90kToSec(maxVisualTicks90k),
    primingNotices,
  };

  return {
    axis,
    requiresMediaSourceRebuild,
    rebuildReason,
    evictBeforeSec,
  };
}

/**
 * Mapeamento inverso exato de tempo visual (ms) para tempo original do run (ms).
 * Na junção exata entre dois runs (B_{k+1}):
 * - `boundary === "in"` mapeia para o início do run seguinte (k+1);
 * - `boundary === "out"` mapeia para o fim do run anterior (k).
 */
export function visualMsToOriginalMs(
  axis: VisualAxisState,
  visualMs: number,
  boundary: "in" | "out" | "playhead" = "playhead"
): number {
  if (axis.runs.length === 0) return 0;
  const targetTicks = msToTicks90k(visualMs);

  for (let i = 0; i < axis.runs.length; i += 1) {
    const run = axis.runs[i];
    const dur = run.v1Ticks90k > run.v0Ticks90k ? run.v1Ticks90k - run.v0Ticks90k : 0n;
    const runVisStart = run.baseVisualTicks90k;
    const runVisEnd = runVisStart + dur;

    if (targetTicks < runVisStart) {
      return ticks90kToMs(run.v0Ticks90k);
    }

    if (targetTicks < runVisEnd) {
      return ticks90kToMs(run.v0Ticks90k + (targetTicks - runVisStart));
    }

    if (targetTicks === runVisEnd) {
      const nextRun = axis.runs[i + 1];
      if (nextRun && nextRun.baseVisualTicks90k === runVisEnd) {
        if (boundary === "out") {
          return ticks90kToMs(run.v1Ticks90k);
        }
        // `in` ou `playhead` na junção exata aponta para o início do próximo run.
        return ticks90kToMs(nextRun.v0Ticks90k);
      }
      return ticks90kToMs(run.v1Ticks90k);
    }
  }

  const last = axis.runs[axis.runs.length - 1];
  return ticks90kToMs(last.v1Ticks90k);
}

/**
 * Converte um instante original da sessão (ms) para tempo visual acumulado (ms).
 */
export function originalMsToVisualMs(axis: VisualAxisState, originalMs: number): number {
  if (axis.runs.length === 0) return 0;
  const targetTicks = msToTicks90k(originalMs);

  for (let i = 0; i < axis.runs.length; i += 1) {
    const run = axis.runs[i];
    if (targetTicks <= run.v0Ticks90k) {
      return ticks90kToMs(run.baseVisualTicks90k);
    }
    if (targetTicks <= run.v1Ticks90k) {
      return ticks90kToMs(run.baseVisualTicks90k + (targetTicks - run.v0Ticks90k));
    }
  }

  const last = axis.runs[axis.runs.length - 1];
  const dur = last.v1Ticks90k > last.v0Ticks90k ? last.v1Ticks90k - last.v0Ticks90k : 0n;
  return ticks90kToMs(last.baseVisualTicks90k + dur);
}

export function findSegmentAtVisualSec(
  axis: VisualAxisState,
  visualSec: number
): AxisSegment | null {
  if (axis.segments.length === 0) return null;
  for (let i = 0; i < axis.segments.length; i += 1) {
    const seg = axis.segments[i];
    const isLast = i === axis.segments.length - 1;
    if (
      visualSec >= seg.visualStartSec &&
      (visualSec < seg.visualEndSec || (isLast && visualSec <= seg.visualEndSec))
    ) {
      return seg;
    }
  }
  if (visualSec < axis.segments[0].visualStartSec) return axis.segments[0];
  return axis.segments[axis.segments.length - 1];
}
