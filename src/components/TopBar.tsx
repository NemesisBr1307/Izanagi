import {
  AlertTriangle,
  ArrowDownToLine,
  BookmarkCheck,
  Clapperboard,
  Film,
  Pause,
  Play,
  Radio,
  Settings,
  ShieldAlert,
  X,
} from "lucide-react";
import {
  describeCaptureStatus,
  type AppTab,
  type SnapshotDto,
} from "../bridge/types";
import type { FeedbackNotice } from "../hooks/useIzanagiState";

interface TopBarProps {
  activeTab: AppTab;
  onSelectTab: (tab: AppTab) => void;
  snapshot: SnapshotDto | null;
  runtimeAvailable: boolean;
  pendingAction: "recording" | "save_last" | "tray" | null;
  feedback: FeedbackNotice | null;
  onToggleRecording: () => void;
  onSaveLast30s: () => void;
  onSendToTray: () => void;
  onDismissFeedback: () => void;
}

const TABS: Array<{ id: AppTab; label: string; icon: typeof Film }> = [
  { id: "timeline", label: "Timeline e Clipes", icon: Film },
  { id: "exports", label: "Exportações", icon: Clapperboard },
  { id: "settings", label: "Configurações", icon: Settings },
];

export function TopBar({
  activeTab,
  onSelectTab,
  snapshot,
  runtimeAvailable,
  pendingAction,
  feedback,
  onToggleRecording,
  onSaveLast30s,
  onSendToTray,
  onDismissFeedback,
}: TopBarProps) {
  const status = describeCaptureStatus(snapshot);
  const canSaveLast =
    runtimeAvailable &&
    pendingAction === null &&
    Boolean(snapshot && (snapshot.activeSessionId || snapshot.readySegmentsCount !== "0"));

  const statusToneClasses: Record<typeof status.tone, string> = {
    recording: "border-recording/50 bg-recording/12 text-text-primary",
    paused: "border-border-subtle bg-bg-elevated text-text-secondary",
    idle: "border-border-subtle bg-bg-elevated text-text-secondary",
    warning: "border-amber-500/45 bg-amber-500/10 text-amber-200",
    error: "border-recording/60 bg-recording/15 text-red-200",
  };

  return (
    <header className="shrink-0 border-b border-border-subtle bg-bg-surface">
      <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-2.5">
        {/* Identidade + estado autoritativo do ator */}
        <div className="flex min-w-0 items-center gap-3">
          <div className="flex items-center gap-2.5 shrink-0">
            <div
              className="flex h-8 w-8 items-center justify-center rounded-md border border-accent/40 bg-accent/15 text-accent-hover"
              aria-hidden="true"
            >
              <svg viewBox="0 0 24 24" className="h-4.5 w-4.5" fill="none">
                <path
                  d="M4 7.5L12 3L20 7.5V16.5L12 21L4 16.5V7.5Z"
                  stroke="currentColor"
                  strokeWidth="1.75"
                />
                <circle cx="12" cy="12" r="3.2" fill="currentColor" />
              </svg>
            </div>
            <div className="leading-tight">
              <div className="text-sm font-semibold tracking-tight text-text-primary">
                Izanagi
              </div>
              <div className="text-[11px] text-text-secondary truncate max-w-[170px]">
                {snapshot?.activeGameName ?? "Sem jogo em captura"}
              </div>
            </div>
          </div>

          <div
            className={`flex items-center gap-2 rounded-md border px-2.5 py-1 text-xs font-medium ${statusToneClasses[status.tone]}`}
            title={status.detail}
            role="status"
            aria-live="polite"
          >
            {status.tone === "recording" ? (
              <Radio className="h-3.5 w-3.5 shrink-0 text-recording" aria-hidden="true" />
            ) : status.tone === "error" ? (
              <ShieldAlert className="h-3.5 w-3.5 shrink-0 text-recording" aria-hidden="true" />
            ) : status.tone === "warning" ? (
              <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-amber-400" aria-hidden="true" />
            ) : (
              <span
                className="h-2 w-2 shrink-0 rounded-full bg-text-secondary/70"
                aria-hidden="true"
              />
            )}
            <span className="whitespace-nowrap">{status.label}</span>
          </div>
        </div>

        {/* Navegação principal (3 áreas da Spec §6.1) */}
        <nav
          aria-label="Navegação principal"
          className="flex items-center gap-1 rounded-md border border-border-subtle bg-bg-base p-0.5"
        >
          {TABS.map(({ id, label, icon: Icon }) => {
            const active = activeTab === id;
            return (
              <button
                key={id}
                type="button"
                onClick={() => onSelectTab(id)}
                aria-current={active ? "page" : undefined}
                className={`flex items-center gap-1.5 rounded px-3 py-1.5 text-xs font-medium transition-colors whitespace-nowrap ${
                  active
                    ? "bg-accent text-text-primary"
                    : "text-text-secondary hover:bg-bg-elevated hover:text-text-primary"
                }`}
              >
                <Icon className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                <span>{label}</span>
              </button>
            );
          })}
        </nav>

        {/* Ações globais compartilhadas com a bandeja e hotkeys (Spec §6.2) */}
        <div className="flex items-center gap-2 shrink-0">
          <button
            type="button"
            onClick={onSaveLast30s}
            disabled={!canSaveLast}
            title={
              canSaveLast
                ? "Salvar os últimos 30 segundos (Ctrl+Alt+F9)"
                : "Indisponível sem sessão ativa ou segmentos gravados"
            }
            className="flex items-center gap-1.5 rounded-md border border-accent/60 bg-accent px-3 py-1.5 text-xs font-medium text-text-primary transition-colors hover:bg-accent-hover disabled:cursor-not-allowed disabled:opacity-45 whitespace-nowrap"
          >
            <BookmarkCheck className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
            <span>{pendingAction === "save_last" ? "Salvando..." : "Salvar últimos 30 s"}</span>
          </button>

          <button
            type="button"
            onClick={onToggleRecording}
            disabled={!runtimeAvailable || !snapshot || pendingAction !== null}
            title={
              status.isManuallyPaused
                ? "Retomar detecção e captura automática (Ctrl+Alt+F10)"
                : "Pausar captura manualmente e selar a sessão atual (Ctrl+Alt+F10)"
            }
            className="flex items-center gap-1.5 rounded-md border border-border-subtle bg-bg-elevated px-3 py-1.5 text-xs font-medium text-text-primary transition-colors hover:border-accent/60 hover:bg-bg-elevated/80 disabled:cursor-not-allowed disabled:opacity-45 whitespace-nowrap"
          >
            {status.isManuallyPaused ? (
              <Play className="h-3.5 w-3.5 shrink-0 text-success" aria-hidden="true" />
            ) : (
              <Pause className="h-3.5 w-3.5 shrink-0 text-text-secondary" aria-hidden="true" />
            )}
            <span>
              {status.isManuallyPaused ? "Retomar captura" : "Pausar captura"}
            </span>
          </button>

          <button
            type="button"
            onClick={onSendToTray}
            disabled={!runtimeAvailable || pendingAction !== null}
            title="Destruir a janela principal e manter o gravador residente na bandeja"
            className="flex items-center gap-1.5 rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 text-xs font-medium text-text-secondary transition-colors hover:border-border-subtle hover:bg-bg-elevated hover:text-text-primary disabled:cursor-not-allowed disabled:opacity-45 whitespace-nowrap"
          >
            <ArrowDownToLine className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
            <span>Enviar à bandeja</span>
          </button>
        </div>
      </div>

      {/* Avisos de capacidade real / modo reduzido / feedback de ação */}
      {(status.capabilityNotices.length > 0 || feedback || !runtimeAvailable) && (
        <div className="flex flex-col gap-1 border-t border-border-subtle bg-bg-base/80 px-4 py-1.5 text-xs">
          {!runtimeAvailable && (
            <div className="flex items-center gap-2 text-amber-200">
              <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-amber-400" aria-hidden="true" />
              <span>
                Visualização fora do host Tauri: os comandos IPC e o protocolo local{" "}
                <code className="font-mono text-text-primary">izanagi-media</code> ficam ativos apenas
                dentro da janela WebView2 do Izanagi.
              </span>
            </div>
          )}

          {status.capabilityNotices.map((notice) => (
            <div key={notice} className="flex items-center gap-2 text-amber-200">
              <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-amber-400" aria-hidden="true" />
              <span>{notice}</span>
            </div>
          ))}

          {feedback && (
            <div
              className={`flex items-center justify-between gap-2 ${
                feedback.tone === "error"
                  ? "text-red-300"
                  : feedback.tone === "success"
                    ? "text-success"
                    : feedback.tone === "warning"
                      ? "text-amber-200"
                      : "text-text-secondary"
              }`}
              role="status"
            >
              <span>{feedback.message}</span>
              <button
                type="button"
                onClick={onDismissFeedback}
                aria-label="Dispensar aviso"
                className="rounded p-0.5 text-text-secondary hover:bg-bg-elevated hover:text-text-primary"
              >
                <X className="h-3.5 w-3.5" aria-hidden="true" />
              </button>
            </div>
          )}
        </div>
      )}
    </header>
  );
}
