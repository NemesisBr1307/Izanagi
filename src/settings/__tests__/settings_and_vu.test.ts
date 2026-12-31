import { describe, expect, it, vi } from "vitest";
import type { AppConfigDto, ConfigStateDto, MicLevelDto } from "../../bridge/types";
import {
  affectsActiveMediaPipeline,
  appendUniqueRules,
  buildConfigPatch,
  captureShortcutFromKeyboardEvent,
  createInitialSettingsDraftState,
  defaultShortcutBindings,
  estimateStorageBudget,
  GB_DECIMAL,
  normalizeRuleEntry,
  parseBufferRootConflictError,
  removeRule,
  settingsDraftReducer,
} from "../model";
import {
  classifyVuBand,
  createMicTestSessionController,
  dbfsToPercent,
  VU_CLIP_DBFS,
  VU_MIN_DBFS,
  VU_YELLOW_DBFS,
} from "../vu";

function makeConfig(overrides: Partial<AppConfigDto> = {}): AppConfigDto {
  return {
    revision: 5,
    buffer_root: "C:\\Izanagi\\Buffer",
    export_root: "C:\\Users\\Demo\\Videos\\IzanagiClips",
    max_width: 1920,
    max_height: 1080,
    fps: 60,
    video_bitrate_bps: 12_000_000,
    aac_bitrate_bps: 128_000,
    retention_secs: 7200,
    max_buffer_bytes: 15 * GB_DECIMAL,
    min_free_reserve_bytes: 2 * GB_DECIMAL,
    pause_resource_release_ms: 10_000,
    stability_ms: 750,
    reconcile_interval_ms: 1000,
    strict_mode: false,
    auto_record_on_start: false,
    pause_when_minimized: true,
    pause_on_focus_loss: false,
    allow_software_h264: false,
    ultrawide_16_9_crop: false,
    audio: {
      game_gain: 1.0,
      discord_gain: 1.0,
      mic_gain: 1.0,
      game_muted: false,
      discord_muted: false,
      mic_muted: false,
      microphone_enabled: false,
      future_nested_field: "keep-me",
    },
    allowlist: ["c:\\games\\eldenring.exe"],
    blocklist: ["discord.exe"],
    known_catalog: [{ exe_key: "c:\\games\\hades2.exe", display_name: "Hades II" }],
    ...overrides,
  };
}

function makeConfigState(configOverrides: Partial<AppConfigDto> = {}): ConfigStateDto {
  return {
    config: makeConfig(configOverrides),
    shortcuts: defaultShortcutBindings(),
    games: [],
    managedBytes: String(3 * GB_DECIMAL),
    freeVolumeBytes: String(40 * GB_DECIMAL),
    autostart: {
      enabled: false,
      registered_command: null,
      current_exe_command: "\"C:\\Izanagi\\izanagi.exe\" --tray",
      path_matches_current_exe: false,
    },
  };
}

describe("Lote 4 — Configurações (rascunho sujo, conflitos, pipeline, orçamento, regras e atalhos)", () => {
  it("preserva rascunho sujo quando `config-changed` ou reload externo chega sem descartar edições", () => {
    let st = createInitialSettingsDraftState();
    st = settingsDraftReducer(st, { type: "LOADED", payload: makeConfigState({ revision: 5 }) });
    expect(st.dirty).toBe(false);

    // Usuário edita retenção no rascunho local.
    st = settingsDraftReducer(st, {
      type: "PATCH_DRAFT",
      updater: (cur) => ({ ...cur, retention_secs: 3600 }),
    });
    expect(st.dirty).toBe(true);
    expect(st.draft?.retention_secs).toBe(3600);

    // Evento externo `config-changed` (ex.: sugestão confirmada ou outra atualização) preserva o rascunho.
    st = settingsDraftReducer(st, { type: "EXTERNAL_CONFIG_CHANGED", revision: "6" });
    expect(st.dirty).toBe(true);
    expect(st.draft?.retention_secs).toBe(3600);
    expect(st.externalRevisionNotice).toContain("preservadas");

    // Mesmo um reload LOADED com revisão 6 NÃO sobrescreve o rascunho sujo.
    st = settingsDraftReducer(st, {
      type: "LOADED",
      payload: makeConfigState({ revision: 6, retention_secs: 7200 }),
    });
    expect(st.serverConfig?.revision).toBe(6);
    expect(st.draft?.retention_secs).toBe(3600);
    expect(st.dirty).toBe(true);
  });

  it("classifica conflito otimista de revisão (`expected_revision`) e recusa de `buffer_root` por jobs ativos", () => {
    let st = createInitialSettingsDraftState();
    st = settingsDraftReducer(st, { type: "LOADED", payload: makeConfigState() });

    st = settingsDraftReducer(st, {
      type: "SAVE_FAILED",
      error: "conflito de revisão de configuração: esperado 5, atual 6",
    });
    expect(st.revisionConflict).toContain("esperado 5, atual 6");
    expect(st.activeJobBufferError).toBeNull();

    st = settingsDraftReducer(st, {
      type: "SAVE_FAILED",
      error: "troca de buffer_root recusada: existem planos ou exportações ativos (export_ids=[42, 43])",
    });
    expect(st.revisionConflict).toBeNull();
    expect(st.activeJobBufferError).not.toBeNull();
    expect(st.activeJobBufferError?.jobIds).toEqual(["42", "43"]);
    expect(parseBufferRootConflictError("erro genérico de disco")).toBeNull();
  });

  it("identifica com exatidão os 9 campos que afetam o pipeline de mídia ativo", () => {
    const base = makeConfig();

    // Alterações que NÃO exigem recriar o pipeline de mídia:
    expect(
      affectsActiveMediaPipeline(base, {
        ...base,
        export_root: "D:\\Clips",
        retention_secs: 3600,
        strict_mode: true,
        auto_record_on_start: true,
        pause_when_minimized: false,
        pause_on_focus_loss: true,
        allowlist: ["c:\\games\\novo.exe"],
        blocklist: ["obs64.exe"],
        audio: { ...base.audio, mic_gain: 1.5, game_muted: true },
      })
    ).toBe(false);

    // Cada um dos 9 campos de mídia/buffer DEVE retornar true:
    const pipelineMutators: Array<(c: AppConfigDto) => AppConfigDto> = [
      (c) => ({ ...c, buffer_root: "D:\\Buffer" }),
      (c) => ({ ...c, max_width: 2560 }),
      (c) => ({ ...c, max_height: 1440 }),
      (c) => ({ ...c, fps: 30 }),
      (c) => ({ ...c, video_bitrate_bps: 18_000_000 }),
      (c) => ({ ...c, aac_bitrate_bps: 192_000 }),
      (c) => ({ ...c, ultrawide_16_9_crop: true }),
      (c) => ({ ...c, allow_software_h264: true }),
      (c) => ({ ...c, audio: { ...c.audio, microphone_enabled: true } }),
    ];

    for (const mutate of pipelineMutators) {
      expect(affectsActiveMediaPipeline(base, mutate(base))).toBe(true);
    }
  });

  it("monta ConfigPatch mínimo omitindo campos inalterados e preservando campos extras em audio", () => {
    const base = makeConfig();
    const draft = makeConfig({
      retention_secs: 5400,
      audio: { ...base.audio, mic_gain: 1.25 },
    });

    const patch = buildConfigPatch(base, draft);
    expect(patch.retention_secs).toBe(5400);
    expect(patch.pause_when_minimized).toBeUndefined();
    expect(patch.pause_on_focus_loss).toBeUndefined();
    expect(patch.audio?.mic_gain).toBe(1.25);
    expect(patch.audio?.future_nested_field).toBe("keep-me");
  });

  it("calcula estimativa de orçamento de armazenamento e normaliza regras allowlist/blocklist", () => {
    const cfg = makeConfig();
    const est = estimateStorageBudget(cfg, 3 * GB_DECIMAL, 40 * GB_DECIMAL);
    expect(est.bytesPerSecond).toBeGreaterThan(1_500_000);
    expect(est.estimatedRetentionGb).toBeGreaterThan(10);
    expect(est.effectiveBudgetBytes).toBe(15 * GB_DECIMAL);
    expect(est.limitedByVolumeFree).toBe(false);

    const tightEst = estimateStorageBudget(cfg, 1 * GB_DECIMAL, 4 * GB_DECIMAL);
    expect(tightEst.limitedByVolumeFree).toBe(true);
    expect(tightEst.effectiveBudgetBytes).toBe(3 * GB_DECIMAL);

    expect(normalizeRuleEntry('  "C:/Games/MyGame.EXE" ')).toBe("c:\\games\\mygame.exe");
    expect(normalizeRuleEntry("UWP:Microsoft.MinecraftUWP")).toBe("uwp:microsoft.minecraftuwp");

    const merged = appendUniqueRules(["c:\\games\\a.exe"], ["C:/Games/A.EXE", "D:\\Games\\B.exe"]);
    expect(merged).toEqual(["c:\\games\\a.exe", "d:\\games\\b.exe"]);
    expect(removeRule(merged, "C:/Games/a.exe")).toEqual(["d:\\games\\b.exe"]);
  });

  it("valida captura de atalhos globais exigindo modificadores e teclas válidas", () => {
    const base = defaultShortcutBindings()[0];
    const noMod = captureShortcutFromKeyboardEvent(
      { code: "F9", ctrlKey: false, altKey: false, shiftKey: false, metaKey: false },
      base
    );
    expect(noMod.error).toContain("modificador");

    const ok = captureShortcutFromKeyboardEvent(
      { code: "KeyK", ctrlKey: true, altKey: false, shiftKey: true, metaKey: false },
      base
    );
    expect(ok.error).toBeUndefined();
    expect(ok.binding?.label).toBe("Ctrl+Shift+K");
    expect(ok.binding?.vk).toBe(0x4b);
  });
});

describe("Lote 4 — Medidor VU de microfone sob demanda (Spec §6.5)", () => {
  it("classifica corretamente as faixas de dBFS (-60 / -6 / -1 dBFS) e percentual", () => {
    expect(classifyVuBand(null)).toBe("silence");
    expect(classifyVuBand(VU_MIN_DBFS)).toBe("silence");
    expect(classifyVuBand(-24)).toBe("green");
    expect(classifyVuBand(VU_YELLOW_DBFS)).toBe("yellow");
    expect(classifyVuBand(-3)).toBe("yellow");
    expect(classifyVuBand(VU_CLIP_DBFS)).toBe("red");
    expect(classifyVuBand(0)).toBe("red");

    expect(dbfsToPercent(-60)).toBe(0);
    expect(dbfsToPercent(-30)).toBeCloseTo(50, 3);
    expect(dbfsToPercent(0)).toBe(100);
  });

  it("só inicia `start_mic_test` sob demanda, atualiza níveis e sempre chama `stop_mic_test` ao desligar ou desmontar sem alterar microphone_enabled", async () => {
    const callbackHolder: { fn: ((lvl: MicLevelDto) => void) | null } = { fn: null };
    const startMicTest = vi.fn(async (opts: {
      draftGain: number;
      draftMuted: boolean;
      onLevel: (level: MicLevelDto) => void;
    }) => {
      callbackHolder.fn = opts.onLevel;
      return { testId: "77" };
    });
    const stopMicTest = vi.fn(async (_testId?: string | null) => true);

    const cfg = makeConfig({ audio: { ...makeConfig().audio, microphone_enabled: false } });
    const observedStates: Array<{ active: boolean; clipping: boolean; readout: string | null }> = [];

    const controller = createMicTestSessionController(
      { startMicTest, stopMicTest },
      (st) => {
        observedStates.push({
          active: st.active,
          clipping: Boolean(st.level?.clipping),
          readout: st.level?.readout ?? null,
        });
      }
    );

    // Ao entrar na tela de Configurações, NUNCA chama start_mic_test automaticamente.
    expect(startMicTest).not.toHaveBeenCalled();

    // Usuário clica explicitamente em "Testar microfone".
    await controller.start(cfg.audio.mic_gain, cfg.audio.mic_muted);
    expect(startMicTest).toHaveBeenCalledTimes(1);
    expect(startMicTest).toHaveBeenCalledWith(expect.objectContaining({monitor:false}));
    expect(cfg.audio.microphone_enabled).toBe(false);

    // Recebe amostra de pico com clipping.
    callbackHolder.fn?.({
      testId: "77",
      dbfs: -0.4,
      peakHoldDbfs: -0.4,
      rmsDbfs: -12,
      normalizedLevel: 0.99,
      normalizedPeakHold: 0.99,
      band: "red",
      clipping: true,
      readout: "-0.4 dBFS",
      deviceName: "USB Mic",
      usingActiveCapture: false,
      error: null,
    });
    expect(controller.getState().level?.clipping).toBe(true);
    expect(observedStates.at(-1)?.clipping).toBe(true);

    // Desligar chama `stop_mic_test("77")` imediatamente.
    await controller.stop();
    expect(stopMicTest).toHaveBeenCalledWith("77");
    expect(controller.getState().active).toBe(false);
    expect(cfg.audio.microphone_enabled).toBe(false);

    // Novo teste interrompido por troca de aba / unmount (`dispose()`) também chama `stop_mic_test`.
    await controller.start(2, false, true);
    expect(startMicTest).toHaveBeenLastCalledWith(expect.objectContaining({monitor:true, draftGain:2}));
    controller.dispose();
    expect(stopMicTest).toHaveBeenCalledTimes(2);
    expect(cfg.audio.microphone_enabled).toBe(false);
  });

  it("interrompe imediatamente no backend se `start_mic_test` resolver após desmontar (corrida de fechamento)", async () => {
    let resolveStart!: (value: { testId: string }) => void;
    const startMicTest = vi.fn(
      () =>
        new Promise<{ testId: string }>((resolve) => {
          resolveStart = resolve;
        })
    );
    const stopMicTest = vi.fn(async () => true);

    const controller = createMicTestSessionController(
      { startMicTest, stopMicTest },
      () => {}
    );

    const startPromise = controller.start(1.0, false);
    controller.dispose();
    resolveStart({ testId: "99" });
    await startPromise;

    expect(stopMicTest).toHaveBeenCalledWith("99");
  });
});
