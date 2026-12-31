import { describe, expect, it } from "vitest";
import { resolveMediaUrl } from "../../bridge/mediaUrl";
import type {
  PlaybackManifestDto,
  SnapshotDto,
  ThumbnailItemDto,
  TimelineSegmentDto,
} from "../../bridge/types";
import {
  coreSyncReducer,
  createInitialCoreSyncState,
} from "../../hooks/useIzanagiState";
import { reconcileAxisWithManifest } from "../../player/axis";
import {
  analyzeSelectionPauses,
  applyTrimInDrag,
  applyTrimOutDrag,
  applyTrimRangeShift,
  computeFitZoomMsPerPx, pendingRecordingMs, thumbnailCellWidth, thumbnailSpans,
  computeTrimHandleHitboxes,
  createClipAroundPlayhead,
  DEFAULT_CLIP_SELECTION_MS,
  estimateSelectionBytesLocal,
  findNearestThumbnailWithin,
  formatBytesPtBr,
  formatDurationCompact,
  formatTimelineClock,
  isEditableKeyboardTarget,
  MAX_ZOOM_MS_PER_PX,
  MIN_TRIM_DURATION_MS,
  MIN_TRIM_HANDLE_HIT_PX,
  MIN_ZOOM_MS_PER_PX,
  panViewportMs,
  sampleVisibleThumbnailCells,
  THUMB_LRU_MAX_BYTES,
  THUMB_LRU_MAX_ITEMS,
  ThumbnailUiLruCache,
  zoomAroundAnchorPx,
} from "../math";

describe("Seleção, atalhos (C, [, ]), hitboxes >= 16 px e zoom ancorado (portado de timeline_editor.rs)", () => {
  it("aplica clamping de alças In/Out, mínimo 500 ms, sem cruzamento e shift preservando duração", () => {
    const minMs = 5_000;
    const maxMs = 65_000;

    expect(applyTrimInDrag(0, 30_000, minMs, maxMs)).toEqual([5_000, 30_000]);
    expect(applyTrimInDrag(40_000, 30_000, minMs, maxMs)).toEqual([
      30_000 - MIN_TRIM_DURATION_MS,
      30_000,
    ]);
    expect(applyTrimOutDrag(20_000, 999_999, minMs, maxMs)).toEqual([20_000, 65_000]);
    expect(applyTrimOutDrag(20_000, 10_000, minMs, maxMs)).toEqual([
      20_000,
      20_000 + MIN_TRIM_DURATION_MS,
    ]);

    expect(applyTrimRangeShift(10_000, 15_000, 30_000, minMs, maxMs)).toEqual([25_000, 40_000]);
    expect(applyTrimRangeShift(100_000, 15_000, 30_000, minMs, maxMs)).toEqual([50_000, 65_000]);
    expect(applyTrimRangeShift(-100_000, 15_000, 30_000, minMs, maxMs)).toEqual([5_000, 20_000]);

    // Sessão menor que 500 ms mantém In < Out dentro dos limites.
    const [shortIn, shortOut] = applyTrimInDrag(100, 300, 100, 300);
    expect(shortIn).toBeLessThan(shortOut);
    expect(shortIn).toBeGreaterThanOrEqual(100);
    expect(shortOut).toBeLessThanOrEqual(300);
  });

  it("cria clipe de 30 s centrado no playhead (C) respeitando bordas e mídia menor que 30 s", () => {
    expect(createClipAroundPlayhead(378_000, 0, 1_200_000, DEFAULT_CLIP_SELECTION_MS)).toEqual([
      363_000, 393_000,
    ]);
    expect(createClipAroundPlayhead(4_000, 0, 1_200_000, DEFAULT_CLIP_SELECTION_MS)).toEqual([
      0, 30_000,
    ]);
    expect(createClipAroundPlayhead(1_198_000, 0, 1_200_000, DEFAULT_CLIP_SELECTION_MS)).toEqual([
      1_170_000, 1_200_000,
    ]);
    // Sessão de apenas 12 s usa toda a mídia disponível.
    expect(createClipAroundPlayhead(6_000, 0, 12_000, DEFAULT_CLIP_SELECTION_MS)).toEqual([
      0, 12_000,
    ]);
  });

  it("mantém hitboxes >= 16 px sem sobreposição mesmo em seleção estreita de 4 px", () => {
    const [[inL, inR], [outL, outR]] = computeTrimHandleHitboxes(
      200,
      204,
      MIN_TRIM_HANDLE_HIT_PX
    );
    expect(inR - inL).toBeGreaterThanOrEqual(MIN_TRIM_HANDLE_HIT_PX - 0.01);
    expect(outR - outL).toBeGreaterThanOrEqual(MIN_TRIM_HANDLE_HIT_PX - 0.01);
    expect(inR).toBeLessThanOrEqual(outL);
  });

  it("ancora zoom no instante sob o cursor dentro de 10..6000 ms/px e aplica pan clamped", () => {
    const totalVis = 1_200_000;
    const viewportW = 1_000;
    const initZoom = 1_200;
    const initScroll = 0;
    const anchorPx = 400;

    const anchorBefore = initScroll + anchorPx * initZoom;
    const { msPerPx: nextZoom, scrollMs: nextScroll } = zoomAroundAnchorPx(
      initZoom,
      initScroll,
      totalVis,
      viewportW,
      anchorPx,
      0.5
    );
    expect(nextZoom).toBe(600);
    const anchorAfter = nextScroll + anchorPx * nextZoom;
    expect(Math.abs(anchorBefore - anchorAfter)).toBeLessThanOrEqual(1);

    // Respeita limites 10..6000 ms/px.
    expect(zoomAroundAnchorPx(12, 0, totalVis, viewportW, 500, 0.2).msPerPx).toBe(
      MIN_ZOOM_MS_PER_PX
    );
    expect(zoomAroundAnchorPx(5_000, 0, totalVis, viewportW, 500, 3.0).msPerPx).toBe(
      MAX_ZOOM_MS_PER_PX
    );

    // Pan não ultrapassa [0, totalVis - visible].
    expect(panViewportMs(0, 99_999_999, totalVis, viewportW, 600)).toBe(600_000);
    expect(panViewportMs(200_000, -99_999_999, totalVis, viewportW, 600)).toBe(0);
    expect(computeFitZoomMsPerPx(1_200_000, 1_000)).toBe(1_200);
  });

  it("formata régua cumulativa MM:SS, durações compactas e bytes em pt-BR", () => {
    expect(formatTimelineClock(0, false)).toBe("00:00");
    expect(formatTimelineClock(10_288, true)).toBe("00:10.2");
    expect(formatTimelineClock(111_000, false)).toBe("01:51");
    // Minutos cumulativos: 1h02m05s = 62:05
    expect(formatTimelineClock(3_725_400, false)).toBe("62:05");
    expect(formatDurationCompact(30_000)).toBe("30s");
    expect(formatDurationCompact(62_000)).toBe("1m02s");
    expect(formatDurationCompact(3_910_000)).toBe("1h05m10s");
    expect(formatBytesPtBr(62_700_000)).toBe("62,7 MB");
  });

  it("desabilita atalhos de teclado quando o foco está em inputs, selects ou botões", () => {
    expect(isEditableKeyboardTarget({ tagName: "INPUT" } as unknown as EventTarget)).toBe(true);
    expect(isEditableKeyboardTarget({ tagName: "SELECT" } as unknown as EventTarget)).toBe(true);
    expect(isEditableKeyboardTarget({ tagName: "BUTTON" } as unknown as EventTarget)).toBe(true);
    expect(isEditableKeyboardTarget({ tagName: "DIV" } as unknown as EventTarget)).toBe(false);
  });
});

describe("Miniaturas, deduplicação, LRU 128 itens / 32 MiB e estimativa local (portado de preview.rs)", () => {
  it("amostra miniaturas únicas sobre 20+ min e usa lacuna neutra (null) sem repetir imagem", () => {
    const manifest: PlaybackManifestDto = {
      storageGeneration: "1",
      sessionId: "42",
      sessionState: "closed",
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
          lastSeq: 1,
          startMs: "0",
          endMs: "1250000",
          primingSamples: 1024,
        },
      ],
      segments: [
        {
          segmentId: "1",
          seq: 1,
          runNo: 1,
          startMs: "0",
          endMs: "1250000",
          startUtcMs: "0",
          endUtcMs: "1250000",
          sizeBytes: "100000000",
          sourceMask: 7,
          videoUrl: "/v1/1/42/video/1.m4s",
          audioUrl: "/v1/1/42/audio/1.m4s",
        },
      ],
      nextAfterSeq: null,
      hasMore: false,
    };
    const { axis } = reconcileAxisWithManifest(null, manifest);

    const thumbs: ThumbnailItemDto[] = Array.from({ length: 625 }, (_, i) => ({
      thumbnailId: String(i + 1),
      segmentId: String(Math.floor(i / 2) + 1),
      sessionId: "42",
      timestampMs: String(i * 2_000),
      width: 160,
      height: 90,
      sizeBytes: "4500",
      url: `/v1/1/42/thumbs/${i + 1}.jpg`,
    }));

    const tail = pendingRecordingMs(true, 10_000, 11_500);
    expect(tail).toBe(1500);
    expect(pendingRecordingMs(false, 10_000, 11_500)).toBe(0);
    expect(computeFitZoomMsPerPx(2000, 1280)).toBe(1.5625);
    expect(thumbnailCellWidth(64)).toBe(114);
    expect(thumbnailCellWidth(90)).toBe(160);
    const spans = thumbnailSpans(axis, thumbs, 0, 1_250_000 + tail, 100, 64);
    expect(spans[0]).toMatchObject({ left: 0, right: 11400, widthPx: 114 });
    expect(spans[0].thumbnail.timestampMs).toBe("6000"); // centro em 5700
    expect(spans.at(-1)?.right).toBe(1_250_000);
    expect(spans.at(-1)?.widthPx).toBe(114);
    expect(spans.every((s, i) => !i || spans[i-1].right === s.left)).toBe(true);
    expect(thumbnailSpans(axis, thumbs, 1_250_000, 1_251_500, 10, 64)).toEqual([]);
    const zoomed = thumbnailSpans(axis, thumbs.slice(0, 1), 0, 2500, 10, 64);
    expect(zoomed.map(s => s.thumbnail.thumbnailId)).toEqual(["1", "1", "1"]);

    const sampled = sampleVisibleThumbnailCells(axis, thumbs, 0, 1_250_000, 12);
    expect(sampled).toHaveLength(12);
    const ids = sampled.map((c) => c.thumbnail!.thumbnailId);
    expect(new Set(ids).size).toBe(12);
    expect(Number(sampled[0].thumbnail!.timestampMs)).toBeLessThan(120_000);
    expect(Number(sampled[11].thumbnail!.timestampMs)).toBeGreaterThan(1_100_000);

    // Se só existem miniaturas nos primeiros 30 s, células em 18:00 viram lacuna neutra (null).
    const only30s = thumbs.slice(0, 16);
    expect(findNearestThumbnailWithin(only30s, 1_080_000, 12_000)).toBeNull();
    const sparseCells = sampleVisibleThumbnailCells(axis, only30s, 0, 1_250_000, 12);
    expect(sparseCells[10].thumbnail).toBeNull();
    expect(sparseCells[11].thumbnail).toBeNull();
  });

  it("impõe teto estrito de 128 itens ou 32 MiB (width*height*4) no LRU de miniaturas", () => {
    // 1) Teto por contagem (128 itens com 320x180x4 = 230.400 B).
    const countLru = new ThumbnailUiLruCache(THUMB_LRU_MAX_ITEMS, THUMB_LRU_MAX_BYTES);
    for (let i = 1; i <= 150; i += 1) {
      countLru.touch(String(i), `/v1/1/42/thumbs/${i}.jpg`, 320, 180);
      expect(countLru.size).toBeLessThanOrEqual(THUMB_LRU_MAX_ITEMS);
      expect(countLru.decodedBytes).toBeLessThanOrEqual(THUMB_LRU_MAX_BYTES);
    }
    expect(countLru.size).toBe(128);
    expect(countLru.decodedBytes).toBe(128 * 320 * 180 * 4);
    countLru.touch("150", "legacy", 160, 90);
    expect(countLru.decodedBytes).toBe((127 * 320 * 180 + 160 * 90) * 4);
    expect(countLru.has("1")).toBe(false);
    expect(countLru.has("150")).toBe(true);

    // 2) Teto por bytes decodificados (32 MiB atingido bem antes de 128 itens com 2048x1024x4 = 8 MiB).
    const byteLru = new ThumbnailUiLruCache(THUMB_LRU_MAX_ITEMS, THUMB_LRU_MAX_BYTES);
    for (let i = 1; i <= 6; i += 1) {
      byteLru.touch(String(i), `/v1/1/42/thumbs/${i}.jpg`, 2048, 1024);
      expect(byteLru.decodedBytes).toBeLessThanOrEqual(THUMB_LRU_MAX_BYTES);
    }
    expect(byteLru.size).toBe(4);
    expect(byteLru.lruToMruIds()).toEqual(["3", "4", "5", "6"]);
    // Promove item "3" para MRU e verifica que "4" é despejado na próxima inserção.
    expect(byteLru.get("3")).toBeDefined();
    byteLru.touch("7", "/v1/1/42/thumbs/7.jpg", 1024, 1024);
    expect(byteLru.lruToMruIds()).toEqual(["5", "6", "3", "7"]);
  });

  it("calcula estimativa local proporcional em RAM e analisa pausas deliberadas vs perda", () => {
    const segs: TimelineSegmentDto[] = [1, 2, 3, 4].map((seq) => {
      const start = (seq - 1) * 5_000;
      const end = start + 5_000;
      return {
        segmentId: String(seq),
        sessionId: "9",
        seq,
        runNo: seq <= 2 ? 1 : 2,
        breakReason: seq <= 2 ? "initial" : "focus",
        startMs: String(seq <= 2 ? start : start + 5_000),
        endMs: String(seq <= 2 ? end : end + 5_000),
        startUtcMs: String(1_750_000_000_000 + start),
        endUtcMs: String(1_750_000_000_000 + end),
        sizeBytes: "10000000",
        sourceMask: 7,
        gameId: "1",
        exeKey: "game.exe",
        gameDisplayName: "Game",
        gameColorRgb: 0x33aaff,
        sessionState: "closed",
        width: 1920,
        height: 1080,
      };
    });

    // Estimativa proporcional em [2_500, 10_000) -> 50% do seg1 + 100% do seg2 = 15_000_000 B.
    expect(estimateSelectionBytesLocal(segs, "9", 2_500, 10_000)).toBe(15_000_000);
    expect(estimateSelectionBytesLocal(segs, "9", 5_000, 5_000)).toBeNull();

    // Análise de pausas: 2 runs, 1 pausa deliberada de 5 s -> estratégia compact.
    const focusPause = analyzeSelectionPauses(segs, "9", 2_500, 22_000);
    expect(focusPause.runCount).toBe(2);
    expect(focusPause.deliberatePauseCount).toBe(1);
    expect(focusPause.compactedPauseMs).toBe(5_000);
    expect(focusPause.requiresSplitFallback).toBe(false);
    expect(focusPause.recommendedStrategy).toBe("compact");

    // Se a quebra for `loss`, exige fallback `split_by_run_no`.
    const withLoss = segs.map((s) => (s.runNo === 2 ? { ...s, breakReason: "loss" } : s));
    const lossPause = analyzeSelectionPauses(withLoss, "9", 2_500, 22_000);
    expect(lossPause.requiresSplitFallback).toBe(true);
    expect(lossPause.recommendedStrategy).toBe("split_by_run_no");
  });

  it("descarta eventos anteriores ao snapshot, reconcilia lacunas de seq e valida URLs de mídia", () => {
    const snap: SnapshotDto = {
      protocolVersion: 2,
      eventSeq: "10",
      configRevision: "1",
      recordingActive: true,
      activePlanCount: 0,
      activeExportIds: [],
      discordRpcCompiled: false,
      driveCompiled: false,
      lastSaveLastSeconds: null,
      captureDiagnostic: null,
      managedBytes: "0",
      freeVolumeBytes: "100000000000",
      activeSessionId: "42",
      activeGameName: "Game",
      activeSessionState: "recording",
      pendingSuggestedGame: null,
      readySegmentsCount: "3",
      latestSegmentId: "30",
      storageGeneration: "1",
      bufferRoot: "C:\\Buffer",
      exportRoot: "C:\\Clips",
    };

    let state = createInitialCoreSyncState(true);
    state = coreSyncReducer(state, {
      type: "SNAPSHOT_LOADED",
      snapshot: snap,
      bufferedEvents: [
        // Evento antigo (seq 9 <= 10) deve ser descartado.
        {
          kind: "capture-changed",
          payload: {
            seq: "9",
            recordingActive: false,
            sessionId: null,
            sessionState: "paused",
            activeGameName: null,
            runNo: null,
            storageGeneration: null,
          },
        },
        // Evento novo (seq 11) deve ser aplicado.
        {
          kind: "segment-sealed",
          payload: {
            seq: "11",
            sessionId: "42",
            segmentId: "31",
            segmentSeq: 4,
            runNo: 1,
            startMs: "15000",
            endMs: "20000",
            thumbnailsWritten: 1,
          },
        },
      ],
    });

    expect(state.snapshot!.recordingActive).toBe(true);
    expect(state.snapshot!.latestSegmentId).toBe("31");
    expect(state.lastAppliedSeq).toBe(11n);
    expect(state.needsReconcile).toBe(false);

    state = coreSyncReducer(state, {
      type: "CORE_EVENT",
      event: { kind: "capture-changed", payload: {
        seq: "12", recordingActive: true, sessionId: null, sessionState: "armed",
        activeGameName: null, runNo: null, storageGeneration: "1",
      } },
    });
    expect(state.snapshot!.activeGameName).toBeNull();
    expect(state.snapshot!.activeSessionId).toBeNull();

    // Lacuna de sequência (12 -> 15) solicita reconciliação.
    state = coreSyncReducer(state, {
      kind: "diagnostic",
      type: "CORE_EVENT",
      event: { kind: "diagnostic", payload: { seq: "15", message: "aviso" } },
    } as never);
    expect(state.needsReconcile).toBe(true);

    // Validação estrita de URLs do protocolo `izanagi-media`.
    expect(resolveMediaUrl("/v1/1/42/video/init.mp4")).toBe(
      "http://izanagi-media.localhost/v1/1/42/video/init.mp4"
    );
    expect(() => resolveMediaUrl("/v1/1/42/video/../secret.m4s")).toThrow();
    expect(() => resolveMediaUrl("/v1/1/42/video/10.m4s?x=1")).toThrow();
  });
});
