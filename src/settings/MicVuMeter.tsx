import { useEffect, useRef, useState } from "react";
import { AlertTriangle, Mic, MicOff, Square } from "lucide-react";
import { isTauriRuntime, startMicTest, stopMicTest } from "../bridge/tauri";
import {
  classifyVuBand,
  createMicTestSessionController,
  dbfsToPercent,
  VU_CLIP_DBFS,
  VU_PEAK_HOLD_MS,
  VU_YELLOW_DBFS,
  type MicTestSessionState,
} from "./vu";

export interface MicVuMeterProps {
  draftGain: number;
  draftMuted: boolean;
  microphoneEnabled: boolean;
  runtimeAvailable?: boolean;
}

const SEGMENT_COUNT = 30;

export function MicVuMeter({
  draftGain,
  draftMuted,
  microphoneEnabled,
  runtimeAvailable = isTauriRuntime(),
}: MicVuMeterProps) {
  const [session, setSession] = useState<MicTestSessionState>({
    active: false,
    starting: false,
    testId: null,
    level: null,
    error: null,
  });

  const [monitor,setMonitor]=useState(false);
  const monitorRef=useRef(false);
  function setListening(value:boolean){monitorRef.current=value; setMonitor(value);}
  const controllerRef = useRef<ReturnType<typeof createMicTestSessionController> | null>(null);
  const gainRef = useRef(draftGain);
  const mutedRef = useRef(draftMuted);
  gainRef.current = draftGain;
  mutedRef.current = draftMuted;

  useEffect(() => {
    const controller = createMicTestSessionController(
      { startMicTest, stopMicTest },
      (nextState) => {
        if (!nextState.active) setListening(false);
        setSession(nextState);
      }
    );
    controllerRef.current = controller;

    // Ao trocar de aba ou desmontar a janela, interrompe imediatamente o teste de microfone.
    return () => {
      controller.dispose();
      controllerRef.current = null;
    };
  }, []);

  // Se o usuário ajustar ganho ou mudo durante um teste ativo, reinicia com debounce curto.
  useEffect(() => {
    if (!session.active || !runtimeAvailable) return;
    const timer = window.setTimeout(() => {
      const ctrl = controllerRef.current;
      if (!ctrl || !ctrl.getState().active) return;
      void ctrl.start(gainRef.current, mutedRef.current, monitorRef.current);
    }, 180);
    return () => window.clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [draftGain, draftMuted]);

  const handleToggle = () => {
    const ctrl = controllerRef.current;
    if (!ctrl || !runtimeAvailable) return;
    if (session.active || session.starting) {
      void ctrl.stop();
    } else {
      void ctrl.start(draftGain, draftMuted);
    }
  };

  const level = session.level;
  const currentPercent = dbfsToPercent(level?.rmsDbfs ?? null);
  const peakPercent = level
    ? Math.max(0, Math.min(100, level.normalizedPeakHold * 100))
    : 0;
  const band = level ? level.band : classifyVuBand(null);
  const clipping = Boolean(level?.clipping);

  const yellowStartPct = dbfsToPercent(VU_YELLOW_DBFS);
  const redStartPct = dbfsToPercent(VU_CLIP_DBFS);

  return (
    <div className="rounded-md border border-border-subtle bg-bg-elevated/60 p-3.5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          {session.active ? (
            <Mic className="h-4 w-4 text-success" aria-hidden="true" />
          ) : (
            <MicOff className="h-4 w-4 text-text-secondary" aria-hidden="true" />
          )}
          <div>
            <div className="text-xs font-semibold text-text-primary">
              Teste de microfone
            </div>
            <div className="text-[11px] text-text-secondary">
              {session.active ? "Fale normalmente. Use fones para evitar eco." : "O teste não altera a gravação do microfone."}
            </div>
          </div>
        </div>

        <div className="flex items-center gap-2">
          {clipping && (
            <span className="inline-flex items-center gap-1 rounded border border-recording/60 bg-recording/20 px-2 py-0.5 text-[11px] font-bold tracking-wide text-red-200">
              <AlertTriangle className="h-3 w-3" aria-hidden="true" />
              Estourando
            </span>
          )}
          <button
            type="button"
            onClick={handleToggle}
            disabled={!runtimeAvailable}
            className={`inline-flex items-center gap-1.5 rounded-md px-3 py-1.5 text-xs font-medium transition-colors disabled:opacity-45 ${
              session.active || session.starting
                ? "border border-recording/50 bg-recording/15 text-red-200 hover:bg-recording/25"
                : "border border-accent/60 bg-accent/20 text-blue-100 hover:bg-accent/30"
            }`}
          >
            {session.active || session.starting ? (
              <>
                <Square className="h-3 w-3 fill-current" aria-hidden="true" />
                <span>{session.starting ? "Iniciando..." : "Parar teste"}</span>
              </>
            ) : (
              <>
                <Mic className="h-3.5 w-3.5" aria-hidden="true" />
                <span>Testar microfone</span>
              </>
            )}
          </button>
        </div>
      </div>

      {session.active && <label className="mt-3 flex items-center gap-2 text-sm">
        <input type="checkbox" checked={monitor} disabled={session.starting && !monitor}
          onChange={event=>{
            setListening(event.target.checked);
            if(event.target.checked) void controllerRef.current?.start(draftGain,draftMuted,true);
            else void controllerRef.current?.stop();
          }}/> Ouvir meu microfone
      </label>}
      {/* Barra segmentada -60 dBFS .. 0 dBFS com marcador de peak-hold 750 ms */}
      <div className="mt-3">
        <div className="relative h-5 overflow-hidden rounded border border-border-subtle bg-bg-base p-0.5">
          <div className="grid h-full grid-cols-30 gap-[2px]">
            {Array.from({ length: SEGMENT_COUNT }, (_, idx) => {
              const segPct = ((idx + 1) / SEGMENT_COUNT) * 100;
              const lit = session.active && currentPercent >= segPct - 1.5;
              let litColor = "bg-emerald-500";
              if (segPct >= redStartPct) {
                litColor = "bg-red-500";
              } else if (segPct >= yellowStartPct) {
                litColor = "bg-amber-400";
              }
              return (
                <div
                  key={idx}
                  className={`h-full rounded-[1px] transition-colors duration-75 ${
                    lit ? litColor : "bg-bg-surface"
                  }`}
                />
              );
            })}
          </div>

          {session.active && peakPercent > 0 && (
            <div
              className={`pointer-events-none absolute top-0 bottom-0 w-[2px] ${
                band === "red" || clipping
                  ? "bg-red-300"
                  : band === "yellow"
                    ? "bg-amber-200"
                    : "bg-white"
              }`}
              style={{ left: `calc(${peakPercent.toFixed(1)}% - 1px)` }}
              title={`Pico retido (${VU_PEAK_HOLD_MS} ms): ${
                level?.peakHoldDbfs != null ? `${level.peakHoldDbfs.toFixed(1)} dBFS` : "—"
              }`}
            />
          )}
        </div>

        {/* Escala de referência */}
        <div className="mt-1 flex items-center justify-between font-mono text-[10px] tabular-nums text-text-secondary">
          <span>Baixo</span><span className="text-emerald-300">Ideal</span><span className="text-red-300">Estourando</span>
        </div>
      </div>

      {/* Leitura numérica e dispositivo */}
      <div className="mt-2.5 flex flex-wrap items-center justify-between gap-2 text-[11px] text-text-secondary">
        <div className="flex flex-wrap items-center gap-3">
          <span>
            Média:{" "}
            <strong className="font-mono tabular-nums text-text-primary">
              {session.active ? (level?.rmsDbfs != null ? level.rmsDbfs.toFixed(1)+" dB" : "—") : "—"}
            </strong>
          </span>
          <span>
            Pico ({VU_PEAK_HOLD_MS} ms):{" "}
            <strong className="font-mono tabular-nums text-text-primary">
              {session.active && level?.peakHoldDbfs != null
                ? `${level.peakHoldDbfs.toFixed(1)} dBFS`
                : "—"}
            </strong>
          </span>
          {level?.deviceName && (
            <span className="truncate max-w-[260px]" title={level.deviceName}>
              Dispositivo: <strong className="text-text-primary">{level.deviceName}</strong>
            </span>
          )}
        </div>

        <span className="text-[10px] text-text-secondary">
          Gravação do microfone:{" "}
          <strong className={microphoneEnabled ? "text-success" : "text-text-primary"}>
            {microphoneEnabled ? "Habilitada na captura" : "Desabilitada na captura"}
          </strong>
        </span>
      </div>

      {session.error && (
        <div className="mt-2 rounded border border-recording/50 bg-recording/10 px-2.5 py-1.5 text-[11px] text-red-200">
          {session.error}
        </div>
      )}
    </div>
  );
}
