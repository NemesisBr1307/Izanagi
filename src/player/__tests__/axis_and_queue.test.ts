import { describe, expect, it, vi } from "vitest";
import type { PlaybackManifestDto } from "../../bridge/types";
import {
  AUDIO_SAMPLE_RATE,
  computeRunOffsets,
  originalMsToVisualMs,
  reconcileAxisWithManifest,
  visualMsToOriginalMs,
} from "../axis";
import {
  DualBufferMseController,
  MAX_CONCURRENT_MEDIA_REQUESTS,
  MAX_PENDING_MEDIA_BYTES,
  type FetchLike,
  type FetchResponseLike,
  type MediaSourceLike,
  type MseRuntimeEnv,
  type SourceBufferLike,
  type TimeRangesLike,
  type VideoElementLike,
} from "../queue";

function makeManifest(overrides: Partial<PlaybackManifestDto> = {}): PlaybackManifestDto {
  return {
    storageGeneration: "1",
    sessionId: "42",
    sessionState: "closed",
    configHash: "cfg-v1-hash",
    width: 1920,
    height: 1080,
    videoCodec: "avc1.4D4028",
    audioCodec: "mp4a.40.2",
    videoInitUrl: "/v1/1/42/video/init.mp4",
    audioInitUrl: "/v1/1/42/audio/init.mp4",
    runs: [
      {
        runNo: 1,
        firstSeq: 1,
        lastSeq: 2,
        startMs: "0",
        endMs: "60000",
        breakReason: "initial",
        metadataVersion: 1,
        primingSamples: 1024,
      },
      {
        runNo: 2,
        firstSeq: 3,
        lastSeq: 4,
        startMs: "1860000",
        endMs: "1920000",
        breakReason: "focus",
        metadataVersion: 1,
        primingSamples: 2112,
      },
    ],
    segments: [
      {
        segmentId: "101",
        seq: 1,
        runNo: 1,
        breakReason: "initial",
        startMs: "0",
        endMs: "30000",
        startUtcMs: "1750000000000",
        endUtcMs: "1750000030000",
        sizeBytes: "6000000",
        sourceMask: 7,
        videoUrl: "/v1/1/42/video/101.m4s",
        audioUrl: "/v1/1/42/audio/101.m4s",
      },
      {
        segmentId: "102",
        seq: 2,
        runNo: 1,
        breakReason: "initial",
        startMs: "30000",
        endMs: "60000",
        startUtcMs: "1750000030000",
        endUtcMs: "1750000060000",
        sizeBytes: "6000000",
        sourceMask: 7,
        videoUrl: "/v1/1/42/video/102.m4s",
        audioUrl: "/v1/1/42/audio/102.m4s",
      },
      {
        segmentId: "103",
        seq: 3,
        runNo: 2,
        breakReason: "focus",
        startMs: "1860000",
        endMs: "1890000",
        startUtcMs: "1750001860000",
        endUtcMs: "1750001890000",
        sizeBytes: "6000000",
        sourceMask: 7,
        videoUrl: "/v1/1/42/video/103.m4s",
        audioUrl: "/v1/1/42/audio/103.m4s",
      },
      {
        segmentId: "104",
        seq: 4,
        runNo: 2,
        breakReason: "focus",
        startMs: "1890000",
        endMs: "1920000",
        startUtcMs: "1750001890000",
        endUtcMs: "1750001920000",
        sizeBytes: "6000000",
        sourceMask: 7,
        videoUrl: "/v1/1/42/video/104.m4s",
        audioUrl: "/v1/1/42/audio/104.m4s",
      },
    ],
    nextAfterSeq: null,
    hasMore: false,
    ...overrides,
  };
}

class FakeTimeRanges implements TimeRangesLike {
  ranges: Array<[number, number]> = [];
  get length(): number {
    return this.ranges.length;
  }
  start(index: number): number {
    return this.ranges[index][0];
  }
  end(index: number): number {
    return this.ranges[index][1];
  }
}

class FakeSourceBuffer implements SourceBufferLike {
  mode = "segments";
  updating = false;
  timestampOffset = 0;
  private _appendWindowStart = 0;
  private _appendWindowEnd = Number.POSITIVE_INFINITY;
  readonly buffered = new FakeTimeRanges();
  readonly listeners = new Map<string, Set<EventListenerOrEventListenerObject>>();
  readonly appendedPayloads: ArrayBuffer[] = [];
  readonly removedRanges: Array<[number, number]> = [];
  readonly windowOps: Array<string> = [];
  throwQuotaOnce = false;

  get appendWindowStart(): number {
    return this._appendWindowStart;
  }
  set appendWindowStart(val: number) {
    // Valida regra estrita MSE: nunca elevar appendWindowStart acima de appendWindowEnd anterior!
    if (val >= this._appendWindowEnd) {
      throw new Error("InvalidAccessError: appendWindowStart >= appendWindowEnd");
    }
    this._appendWindowStart = val;
    this.windowOps.push(`start=${val}`);
  }

  get appendWindowEnd(): number {
    return this._appendWindowEnd;
  }
  set appendWindowEnd(val: number) {
    this._appendWindowEnd = val;
    this.windowOps.push(`end=${val}`);
  }

  appendBuffer(data: ArrayBuffer | ArrayBufferView): void {
    if (this.throwQuotaOnce) {
      this.throwQuotaOnce = false;
      const err = new Error("quota exceeded");
      err.name = "QuotaExceededError";
      throw err;
    }
    const buf = data instanceof ArrayBuffer ? data : data.buffer.slice(0);
    this.appendedPayloads.push(buf as ArrayBuffer);
    this.updating = true;
    queueMicrotask(() => {
      this.updating = false;
      this.emit("updateend");
    });
  }

  remove(start: number, end: number): void {
    this.removedRanges.push([start, end]);
    this.updating = true;
    queueMicrotask(() => {
      this.updating = false;
      this.emit("updateend");
    });
  }

  abort(): void {}

  addEventListener(type: string, listener: EventListenerOrEventListenerObject): void {
    let set = this.listeners.get(type);
    if (!set) {
      set = new Set();
      this.listeners.set(type, set);
    }
    set.add(listener);
  }

  removeEventListener(type: string, listener: EventListenerOrEventListenerObject): void {
    this.listeners.get(type)?.delete(listener);
  }

  emit(type: string): void {
    for (const listener of this.listeners.get(type) ?? []) {
      if (typeof listener === "function") listener(new Event(type));
      else listener.handleEvent(new Event(type));
    }
  }
}

class FakeMediaSource implements MediaSourceLike {
  readyState = "open";
  duration = Number.NaN;
  readonly buffers = new Map<string, FakeSourceBuffer>();
  addSourceBuffer(mimeType: string): SourceBufferLike {
    const sb = new FakeSourceBuffer();
    this.buffers.set(mimeType, sb);
    return sb;
  }
  addEventListener(): void {}
  removeEventListener(): void {}
}

function makeFakeVideo(): VideoElementLike {
  return {
    currentTime: 0,
    paused: true,
    muted: false,
    volume: 1,
    src: "",
    buffered: new FakeTimeRanges(),
    play() {
      this.paused = false;
      return Promise.resolve();
    },
    pause() {
      this.paused = true;
    },
    load() {},
    removeAttribute() {},
  };
}

describe("Eixo visual inteiro 90 kHz, priming AAC e estabilidade sob FIFO (Spec §5.3)", () => {
  it("comprime pausas multi-run e mapeia com exatidão In (próximo run) e Out (run anterior) na junção", () => {
    const manifest = makeManifest();
    const { axis, requiresMediaSourceRebuild } = reconcileAxisWithManifest(null, manifest);

    expect(requiresMediaSourceRebuild).toBe(false);
    expect(axis.runs).toHaveLength(2);
    expect(axis.pauses).toHaveLength(1);
    expect(axis.pauses[0].realPauseMs).toBe(1_800_000);
    expect(axis.pauses[0].visualMs).toBe(60_000);
    expect(axis.maxVisualTimeSec).toBe(120);

    // Roundtrip dentro dos dois runs.
    for (const origMs of [0, 15_000, 59_500, 1_860_500, 1_895_000, 1_920_000]) {
      const vis = originalMsToVisualMs(axis, origMs);
      const back = visualMsToOriginalMs(axis, vis, "playhead");
      expect(back).toBe(origMs);
    }

    // Na junção exata (60_000 ms visual):
    // In -> início do run 2 (1_860_000 ms); Out -> fim do run 1 (60_000 ms).
    expect(visualMsToOriginalMs(axis, 60_000, "in")).toBe(1_860_000);
    expect(visualMsToOriginalMs(axis, 60_000, "out")).toBe(60_000);
  });

  it("mantém B e V0 estáveis sob rotação FIFO avançando apenas minVisualTime sem recriar MediaSource", () => {
    const initial = reconcileAxisWithManifest(null, makeManifest());
    expect(initial.axis.minVisualTimeSec).toBe(0);
    expect(initial.axis.runs[1].baseVisualTicks90k).toBe(60n * 90_000n);

    // FIFO expira o segmento 101 (0..30s do run 1).
    const afterFifo = reconcileAxisWithManifest(
      initial.axis,
      makeManifest({
        runs: [
          {
            runNo: 1,
            firstSeq: 2,
            lastSeq: 2,
            startMs: "30000",
            endMs: "60000",
            breakReason: "initial",
            metadataVersion: 1,
            primingSamples: 0, // zero tardio não deve sobrescrever 1024 já conhecido!
          },
          {
            runNo: 2,
            firstSeq: 3,
            lastSeq: 4,
            startMs: "1860000",
            endMs: "1920000",
            breakReason: "focus",
            metadataVersion: 1,
            primingSamples: 2112,
          },
        ],
        segments: makeManifest().segments.slice(1),
      })
    );

    expect(afterFifo.requiresMediaSourceRebuild).toBe(false);
    expect(afterFifo.evictBeforeSec).toBe(30);
    expect(afterFifo.axis.minVisualTimeSec).toBe(30);
    // B e V0 do run 1 e run 2 permaneceram imutáveis!
    expect(afterFifo.axis.runs[0].v0Ticks90k).toBe(0n);
    expect(afterFifo.axis.runs[0].primingSamples).toBe(1024);
    expect(afterFifo.axis.runs[1].baseVisualTicks90k).toBe(60n * 90_000n);
    expect(afterFifo.axis.segments[0].visualStartSec).toBe(30);
  });

  it("calcula offsets de priming para 1024, 1600, 2112, fallback v1 e origem indeterminada", () => {
    const manifest = makeManifest({
      sessionState: "recording",
      runs: [
        {
          runNo: 1,
          firstSeq: 1,
          lastSeq: 1,
          startMs: "0",
          endMs: "10000",
          metadataVersion: 1,
          primingSamples: 1024,
        },
        {
          runNo: 2,
          firstSeq: 2,
          lastSeq: 2,
          startMs: "20000",
          endMs: "30000",
          metadataVersion: 1,
          primingSamples: 1600,
        },
        {
          runNo: 3,
          firstSeq: 3,
          lastSeq: 3,
          startMs: "40000",
          endMs: "50000",
          metadataVersion: 1,
          primingSamples: 2112,
        },
        {
          runNo: 4,
          firstSeq: 4,
          lastSeq: 4,
          startMs: "60000",
          endMs: "70000",
          metadataVersion: 1,
          primingSamples: 0, // v1 fallback -> 1024 estimado
        },
        {
          runNo: 5,
          firstSeq: 5,
          lastSeq: 5,
          startMs: "80000",
          endMs: "90000",
          metadataVersion: 2,
          primingSamples: 0, // origem indeterminada -> 0 + aviso
        },
      ],
      segments: [],
    });

    const { axis } = reconcileAxisWithManifest(null, manifest);
    const o1 = computeRunOffsets(axis.runs[0]);
    const o2 = computeRunOffsets(axis.runs[1]);
    const o3 = computeRunOffsets(axis.runs[2]);
    const o4 = computeRunOffsets(axis.runs[3]);
    const o5 = computeRunOffsets(axis.runs[4]);

    expect(o1.offsetAudioSec).toBeCloseTo(o1.offsetVideoSec - 1024 / AUDIO_SAMPLE_RATE, 8);
    expect(o2.offsetAudioSec).toBeCloseTo(o2.offsetVideoSec - 1600 / AUDIO_SAMPLE_RATE, 8);
    expect(o3.offsetAudioSec).toBeCloseTo(o3.offsetVideoSec - 2112 / AUDIO_SAMPLE_RATE, 8);
    expect(axis.runs[3].primingSamples).toBe(1024);
    expect(axis.runs[3].primingSource).toBe("v1_fallback_1024");
    expect(o4.offsetAudioSec).toBeCloseTo(o4.offsetVideoSec - 1024 / AUDIO_SAMPLE_RATE, 8);
    expect(axis.runs[4].primingSamples).toBe(0);
    expect(axis.runs[4].primingSource).toBe("indeterminate");
    // Último run aberto em sessão `recording` mantém appendWindowEnd = Infinity!
    expect(o5.audioAppendWindowEndSec).toBe(Number.POSITIVE_INFINITY);
    expect(o1.audioAppendWindowEndSec).toBe(10);
    expect(axis.primingNotices.length).toBeGreaterThanOrEqual(2);
  });

  it("exige reconstrução do MediaSource apenas em troca de sessão, geração ou configHash", () => {
    const base = reconcileAxisWithManifest(null, makeManifest()).axis;

    expect(
      reconcileAxisWithManifest(base, makeManifest({ sessionId: "99" })).requiresMediaSourceRebuild
    ).toBe(true);
    expect(
      reconcileAxisWithManifest(base, makeManifest({ storageGeneration: "2" }))
        .requiresMediaSourceRebuild
    ).toBe(true);
    expect(
      reconcileAxisWithManifest(base, makeManifest({ configHash: "new-hash" }))
        .requiresMediaSourceRebuild
    ).toBe(true);
  });
});

describe("DualBufferMseController (filas independentes, orçamento 4 req/32 MiB, 204, 410, QuotaExceeded, StrictMode)", () => {
  it("o último clique vence mesmo se a leitura cancelada responder depois", async () => {
    let hold = false;
    const releases: Array<() => void> = [];
    const signals: AbortSignal[] = [];
    const video = makeFakeVideo();
    const ctrl = new DualBufferMseController(video, {
      createMediaSource: () => new FakeMediaSource(),
      createObjectURL: () => "blob:seek",
      revokeObjectURL: vi.fn(),
      isTypeSupported: () => true,
      fetch: async (_, init) => {
        if (hold) {
          signals.push(init!.signal!);
          await new Promise<void>(resolve => releases.push(resolve));
        }
        return {ok:true,status:200,arrayBuffer:async()=>new ArrayBuffer(8)};
      }
    });
    await ctrl.applyManifest(makeManifest());
    hold = true;
    const first = ctrl.seekToVisualSec(12);
    expect(ctrl.isSeeking()).toBe(true);
    hold = false;
    await ctrl.seekToVisualSec(72);
    expect(signals.length).toBeGreaterThan(0);
    expect(signals.every(s => s.aborted)).toBe(true);
    releases.forEach(resolve => resolve());
    await first;
    expect(video.currentTime).toBe(72);
    expect(ctrl.isSeeking()).toBe(false);
    ctrl.dispose();
  });

  it("respeita teto de 4 requisições / 32 MiB, restaura appendWindowEnd=Infinity antes de start e trata 204, 410, QuotaExceeded e FIFO sem recriar MediaSource", async () => {
    let activeFetches = 0;
    let peakFetches = 0;
    let lastMs: FakeMediaSource | null = null;
    let return410ForSeg104 = false;
    let return204ForAudio103 = true;

    const fakeFetch: FetchLike = async (url): Promise<FetchResponseLike> => {
      activeFetches += 1;
      peakFetches = Math.max(peakFetches, activeFetches);
      try {
        await Promise.resolve();
        if (return410ForSeg104 && url.endsWith("/104.m4s")) {
          return { status: 410, ok: false, arrayBuffer: async () => new ArrayBuffer(0) };
        }
        if (return204ForAudio103 && url.includes("/audio/103.m4s")) {
          return { status: 204, ok: true, arrayBuffer: async () => new ArrayBuffer(0) };
        }
        return {
          status: 200,
          ok: true,
          arrayBuffer: async () => new Uint8Array([0, 0, 0, 8, 1, 2, 3, 4]).buffer,
        };
      } finally {
        activeFetches -= 1;
      }
    };

    const env: MseRuntimeEnv = {
      createMediaSource: () => {
        lastMs = new FakeMediaSource();
        return lastMs;
      },
      isTypeSupported: () => true,
      createObjectURL: () => "blob:izanagi-test-1",
      revokeObjectURL: vi.fn(),
      fetch: fakeFetch,
    };

    const onManifestStale = vi.fn();
    const video = makeFakeVideo();
    const ctrl = new DualBufferMseController(video, env, { onManifestStale });

    await ctrl.applyManifest(makeManifest());
    expect(peakFetches).toBeLessThanOrEqual(MAX_CONCURRENT_MEDIA_REQUESTS);
    expect(ctrl.getStatus().pendingBytes).toBeLessThanOrEqual(MAX_PENDING_MEDIA_BYTES);
    expect(ctrl.getStatus().mediaSourceGeneration).toBe(1);
    expect(video.paused).toBe(true);

    // Verifica que o SourceBuffer de áudio recebeu appendWindowEnd=Infinity antes de appendWindowStart.
    const audioSb = lastMs!.buffers.get('audio/mp4; codecs="mp4a.40.2"')!;
    expect(audioSb).toBeDefined();
    expect(audioSb.windowOps[0]).toBe("end=Infinity");

    // Seek para o segmento 103 (Mix 204 No Content): nunca faz append vazio e registra ausência de Mix.
    await ctrl.seekToVisualSec(65);
    expect(ctrl.getStatus().mixAbsentSegmentCount).toBe(1);

    // Simula QuotaExceededError no vídeo -> deve tentar novamente uma vez sem falhar.
    const videoSb = lastMs!.buffers.get('video/mp4; codecs="avc1.4D4028"')!;
    videoSb.buffered.ranges = [[0, 60]];
    videoSb.throwQuotaOnce = true;
    await ctrl.seekToVisualSec(15);
    expect(ctrl.getStatus().phase).toBe("ready");

    // Rotação FIFO de prefixo NÃO recria o MediaSource (mesma mediaSourceGeneration = 1)
    // e enfileira remove(0, 30).
    await ctrl.applyManifest(
      makeManifest({
        segments: makeManifest().segments.slice(1),
      })
    );
    expect(ctrl.getStatus().mediaSourceGeneration).toBe(1);
    expect(videoSb.removedRanges.some(([s, e]) => s === 0 && e === 30)).toBe(true);

    // HTTP 410 Gone dispara onManifestStale.
    return410ForSeg104 = true;
    videoSb.buffered.ranges = [];
    audioSb.buffered.ranges = [];
    await ctrl.seekToVisualSec(105);
    expect(onManifestStale).toHaveBeenCalled();

    // Play no fim selado salta para o `In` da seleção válida (45 s).
    return410ForSeg104 = false;
    video.currentTime = 120;
    await ctrl.play(45);
    expect(video.currentTime).toBe(45);
    expect(video.paused).toBe(false);

    // Limpeza dupla idempotente sob React 19 StrictMode.
    ctrl.dispose();
    ctrl.dispose();
    expect(env.revokeObjectURL).toHaveBeenCalledTimes(1);
  });

  it("entra em fallback com motivo legível quando codec não é suportado sem quebrar o restante da UI", async () => {
    const env: MseRuntimeEnv = {
      createMediaSource: () => new FakeMediaSource(),
      isTypeSupported: () => false,
      createObjectURL: () => "blob:unused",
      revokeObjectURL: vi.fn(),
      fetch: vi.fn(),
    };
    const ctrl = new DualBufferMseController(makeFakeVideo(), env);
    await ctrl.applyManifest(makeManifest());
    expect(ctrl.getStatus().phase).toBe("fallback");
    expect(ctrl.getStatus().errorReason).toContain("Codec não suportado");
    ctrl.dispose();
  });
});
