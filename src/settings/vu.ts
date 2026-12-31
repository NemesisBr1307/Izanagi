import type { MicLevelDto, StartMicTestDto, VuBandName } from "../bridge/types";

export const VU_MIN_DBFS = -60;
export const VU_YELLOW_DBFS = -6;
export const VU_CLIP_DBFS = -1;
export const VU_PEAK_HOLD_MS = 750;

export function classifyVuBand(dbfs: number | null): VuBandName {
  if (dbfs === null || !Number.isFinite(dbfs) || dbfs <= VU_MIN_DBFS) {
    return "silence";
  }
  if (dbfs >= VU_CLIP_DBFS) {
    return "red";
  }
  if (dbfs >= VU_YELLOW_DBFS) {
    return "yellow";
  }
  return "green";
}

export function dbfsToPercent(dbfs: number | null): number {
  if (dbfs === null || !Number.isFinite(dbfs) || dbfs <= VU_MIN_DBFS) {
    return 0;
  }
  const clamped = Math.min(0, Math.max(VU_MIN_DBFS, dbfs));
  return ((clamped - VU_MIN_DBFS) / (0 - VU_MIN_DBFS)) * 100;
}

export interface MicTestTransport {
  startMicTest: (options: {
    monitor?: boolean;
    draftGain: number;
    draftMuted: boolean;
    onLevel: (level: MicLevelDto) => void;
  }) => Promise<StartMicTestDto>;
  stopMicTest: (testId?: string | null) => Promise<boolean>;
}

export interface MicTestSessionState {
  active: boolean;
  starting: boolean;
  testId: string | null;
  level: MicLevelDto | null;
  error: string | null;
}

/**
 * Controlador determinístico de ciclo de vida do teste de microfone sob demanda.
 * Garante:
 * - `start_mic_test` só é chamado quando o usuário ativa explicitamente o teste;
 * - `stop_mic_test` é sempre chamado imediatamente ao desligar, trocar de aba ou desmontar;
 * - respostas tardias após `stop()` ou `dispose()` são ignoradas e interrompidas no backend;
 * - nunca altera `microphone_enabled`.
 */
export function createMicTestSessionController(
  transport: MicTestTransport,
  onStateChange: (state: MicTestSessionState) => void
) {
  let state: MicTestSessionState = {
    active: false,
    starting: false,
    testId: null,
    level: null,
    error: null,
  };
  let disposed = false;
  let seq = 0;

  const emit = () => {
    onStateChange({ ...state });
  };

  async function start(draftGain: number, draftMuted: boolean, monitor = false): Promise<void> {
    if (disposed) return;
    const mySeq = ++seq;
    const prevId = state.testId;
    if (prevId) {
      void transport.stopMicTest(prevId).catch(() => false);
    }

    state = {
      ...state,
      active: true,
      starting: true,
      testId: null,
      error: null,
    };
    emit();

    try {
      const started = await transport.startMicTest({
        monitor,
        draftGain,
        draftMuted,
        onLevel: (level) => {
          if (disposed || seq !== mySeq) return;
          if (state.testId && level.testId !== state.testId) return;
          state = {
            ...state,
            starting: false,
            level,
            error: level.error ?? null,
          };
          emit();
        },
      });

      if (disposed || seq !== mySeq) {
        await transport.stopMicTest(started.testId).catch(() => false);
        return;
      }

      state = {
        ...state,
        active: true,
        starting: false,
        testId: started.testId,
        error: null,
      };
      emit();
    } catch (err) {
      if (disposed || seq !== mySeq) return;
      state = {
        active: false,
        starting: false,
        testId: null,
        level: null,
        error: `Falha ao iniciar teste de microfone: ${String(err)}`,
      };
      emit();
    }
  }

  async function stop(): Promise<void> {
    const wasActive = state.active || state.starting || state.testId !== null;
    const idToStop = state.testId;
    seq += 1;

    state = {
      active: false,
      starting: false,
      testId: null,
      level: null,
      error: null,
    };
    if (!disposed) {
      emit();
    }

    if (wasActive) {
      await transport.stopMicTest(idToStop).catch(() => false);
    }
  }

  function dispose(): void {
    disposed = true;
    if (state.active || state.starting || state.testId !== null) {
      const idToStop = state.testId;
      seq += 1;
      state = {
        active: false,
        starting: false,
        testId: null,
        level: null,
        error: null,
      };
      void transport.stopMicTest(idToStop).catch(() => false);
    }
  }

  function getState(): MicTestSessionState {
    return { ...state };
  }

  return {
    start,
    stop,
    dispose,
    getState,
  };
}
