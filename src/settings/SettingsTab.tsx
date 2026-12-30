import { useCallback, useEffect, useMemo, useReducer, useRef, useState } from "react";
import {
  AlertTriangle,
  AppWindow,
  Check,
  FolderOpen,
  Gamepad2,
  HardDrive,
  Info,
  Keyboard,
  Plus,
  RefreshCw,
  RotateCcw,
  Save,
  ShieldAlert,
  Sliders,
  Trash2,
  Volume2,
  VolumeX,
  X,
} from "lucide-react";
import {
  chooseFolder,
  chooseGame,
  getConfig,
  isTauriRuntime,
  listWindows,
  resolveSuggestedGame,
  setAutostart,
  setConfig,
  setShortcuts,
} from "../bridge/tauri";
import type {
  OpenWindowDto,
  ShortcutActionName,
  SnapshotDto,
  SuggestedGameAction,
} from "../bridge/types";
import type { FeedbackNotice } from "../hooks/useIzanagiState";
import { formatBytesPtBr } from "../timeline/math";
import { MicVuMeter } from "./MicVuMeter";
import {
  AAC_BITRATE_PRESETS,
  affectsActiveMediaPipeline,
  appendUniqueRules,
  buildConfigPatch,
  captureShortcutFromKeyboardEvent,
  createInitialSettingsDraftState,
  defaultShortcutBindings,
  estimateStorageBudget,
  formatDurationShortPtBr,
  FPS_PRESETS,
  GB_DECIMAL,
  normalizeRuleEntry,
  removeRule,
  RESOLUTION_PRESETS,
  settingsDraftReducer,
  translateShortcutActionPtBr,
} from "./model";

export interface SettingsTabProps {
  snapshot: SnapshotDto | null;
  configChangedVersion: number;
  onRefreshSnapshot: () => Promise<void> | void;
  onNotify?: (tone: FeedbackNotice["tone"], message: string) => void;
}

export function SettingsTab({
  snapshot,
  configChangedVersion,
  onRefreshSnapshot,
  onNotify,
}: SettingsTabProps) {
  const runtimeAvailable = isTauriRuntime();
  const [state, dispatch] = useReducer(
    settingsDraftReducer,
    undefined,
    createInitialSettingsDraftState
  );

  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [savingShortcuts, setSavingShortcuts] = useState(false);
  const [togglingAutostart, setTogglingAutostart] = useState(false);
  const [resolvingSuggestion, setResolvingSuggestion] = useState(false);
  const [dialogBusy, setDialogBusy] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);

  // Entradas manuais de regras de detecção
  const [allowInput, setAllowInput] = useState("");
  const [blockInput, setBlockInput] = useState("");
  const [openWindows, setOpenWindows] = useState<OpenWindowDto[]>([]);
  const [loadingWindows, setLoadingWindows] = useState(false);
  const [showWindowPicker, setShowWindowPicker] = useState(false);

  // Captura de atalho global
  const [capturingAction, setCapturingAction] = useState<ShortcutActionName | null>(null);
  const [captureHint, setCaptureHint] = useState<string | null>(null);

  const dirtyRef = useRef(state.dirty);
  dirtyRef.current = state.dirty;

  const loadConfig = useCallback(
    async (forceDiscard = false) => {
      if (!runtimeAvailable) return;
      setLoading(true);
      setLoadError(null);
      try {
        const cfg = await getConfig();
        if (forceDiscard) {
          dispatch({ type: "DISCARD_DRAFT" });
        }
        dispatch({ type: "LOADED", payload: cfg });
      } catch (err) {
        setLoadError(`Não foi possível carregar configurações: ${String(err)}`);
      } finally {
        setLoading(false);
      }
    },
    [runtimeAvailable]
  );

  useEffect(() => {
    void loadConfig(false);
  }, [loadConfig]);

  // Reage ao evento `config-changed`: recarrega se limpo; preserva rascunho + avisa se sujo.
  const prevConfigChangedRef = useRef(configChangedVersion);
  useEffect(() => {
    if (configChangedVersion === prevConfigChangedRef.current) return;
    prevConfigChangedRef.current = configChangedVersion;
    if (dirtyRef.current) {
      dispatch({
        type: "EXTERNAL_CONFIG_CHANGED",
        revision: snapshot?.configRevision ?? null,
      });
    } else {
      void loadConfig(false);
    }
  }, [configChangedVersion, snapshot?.configRevision, loadConfig]);

  // Captura de combinação de teclas quando o usuário edita um atalho global.
  useEffect(() => {
    if (!capturingAction) return;
    const onKeyDown = (ev: KeyboardEvent) => {
      ev.preventDefault();
      ev.stopPropagation();
      if (ev.key === "Escape") {
        setCapturingAction(null);
        setCaptureHint(null);
        return;
      }
      if (["Control", "Alt", "Shift", "Meta"].includes(ev.key)) {
        return;
      }
      const target = state.draftShortcuts.find((s) => s.action === capturingAction);
      if (!target) {
        setCapturingAction(null);
        return;
      }
      const captured = captureShortcutFromKeyboardEvent(ev, target);
      if (captured.error) {
        setCaptureHint(captured.error);
        return;
      }
      if (captured.binding) {
        const updated = state.draftShortcuts.map((s) =>
          s.action === capturingAction ? captured.binding! : s
        );
        dispatch({ type: "UPDATE_SHORTCUT_DRAFT", bindings: updated });
        setCapturingAction(null);
        setCaptureHint(null);
      }
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [capturingAction, state.draftShortcuts]);

  const draft = state.draft;
  const serverConfig = state.serverConfig;

  const pipelineImpact = useMemo(
    () => affectsActiveMediaPipeline(serverConfig, draft),
    [serverConfig, draft]
  );

  const storageEstimate = useMemo(() => {
    if (!draft) return null;
    return estimateStorageBudget(draft, state.managedBytes, state.freeVolumeBytes);
  }, [draft, state.managedBytes, state.freeVolumeBytes]);

  const handleSaveConfig = async () => {
    if (!runtimeAvailable || !draft || !serverConfig || !state.dirty) return;
    const patch = buildConfigPatch(serverConfig, draft);
    if (Object.keys(patch).length === 0) return;

    setSaving(true);
    try {
      const updated = await setConfig(String(serverConfig.revision), patch);
      dispatch({ type: "SAVED_SUCCESS", config: updated.config });
      onNotify?.(
        "success",
        pipelineImpact
          ? `Configurações salvas (revisão ${updated.config.revision}). Pipeline de mídia atualizado.`
          : `Configurações salvas (revisão ${updated.config.revision}) sem interromper a sessão ativa.`
      );
      await onRefreshSnapshot();
    } catch (err) {
      const msg = String(err);
      dispatch({ type: "SAVE_FAILED", error: msg });
      onNotify?.("error", `Não foi possível salvar configurações: ${msg}`);
    } finally {
      setSaving(false);
    }
  };

  const handlePickFolder = async (target: "buffer_root" | "export_root") => {
    if (!runtimeAvailable || !draft || dialogBusy) return;
    setDialogBusy(true);
    try {
      const initialDir = target === "buffer_root" ? draft.buffer_root : draft.export_root;
      const picked = await chooseFolder({ target, initialDir });
      if (!picked) return; // Cancelamento mantém o rascunho intacto.
      dispatch({
        type: "PATCH_DRAFT",
        updater: (cur) => ({
          ...cur,
          [target]: picked,
        }),
      });
    } catch (err) {
      onNotify?.("error", `Falha ao abrir seletor de pasta: ${String(err)}`);
    } finally {
      setDialogBusy(false);
    }
  };

  const handlePickGames = async () => {
    if (!runtimeAvailable || !draft || dialogBusy) return;
    setDialogBusy(true);
    try {
      const pickedPaths = await chooseGame();
      if (!pickedPaths || pickedPaths.length === 0) return; // Cancelamento mantém o rascunho limpo.
      dispatch({
        type: "PATCH_DRAFT",
        updater: (cur) => ({
          ...cur,
          allowlist: appendUniqueRules(cur.allowlist, pickedPaths),
        }),
      });
      onNotify?.(
        "info",
        `${pickedPaths.length} executável(is) adicionado(s) ao rascunho da Allowlist. Salve para aplicar.`
      );
    } catch (err) {
      onNotify?.("error", `Falha ao selecionar executável de jogo: ${String(err)}`);
    } finally {
      setDialogBusy(false);
    }
  };

  const handleLoadOpenWindows = async () => {
    if (!runtimeAvailable) return;
    setShowWindowPicker(true);
    setLoadingWindows(true);
    try {
      const wins = await listWindows();
      setOpenWindows(wins);
    } catch (err) {
      onNotify?.("error", `Falha ao listar janelas abertas: ${String(err)}`);
    } finally {
      setLoadingWindows(false);
    }
  };

  const handleResolveSuggestion = async (action: SuggestedGameAction) => {
    const suggestion = snapshot?.pendingSuggestedGame;
    if (!runtimeAvailable || !suggestion) return;
    setResolvingSuggestion(true);
    try {
      await resolveSuggestedGame(suggestion.exe_key, suggestion.display_name, action);
      const label =
        action === "allow_and_record"
          ? `${suggestion.display_name} confirmado e liberado para gravação.`
          : action === "block"
            ? `${suggestion.display_name} adicionado à Blocklist.`
            : `Sugestão de ${suggestion.display_name} ignorada.`;
      onNotify?.(action === "block" ? "warning" : "success", label);
      await onRefreshSnapshot();
      if (!dirtyRef.current) {
        await loadConfig(false);
      }
    } catch (err) {
      onNotify?.("error", `Falha ao resolver sugestão de jogo: ${String(err)}`);
    } finally {
      setResolvingSuggestion(false);
    }
  };

  const handleSaveShortcuts = async () => {
    if (!runtimeAvailable || !state.shortcutsDirty) return;
    setSavingShortcuts(true);
    try {
      const saved = await setShortcuts(state.draftShortcuts);
      dispatch({ type: "SHORTCUTS_SAVED", bindings: saved });
      onNotify?.("success", "Atalhos globais registrados no Windows.");
    } catch (err) {
      const msg = String(err);
      dispatch({ type: "SHORTCUTS_FAILED", error: msg });
      onNotify?.("error", msg);
    } finally {
      setSavingShortcuts(false);
    }
  };

  const handleToggleAutostart = async (nextEnabled: boolean) => {
    if (!runtimeAvailable) return;
    setTogglingAutostart(true);
    try {
      const status = await setAutostart(nextEnabled);
      dispatch({ type: "AUTOSTART_UPDATED", status });
      onNotify?.(
        "success",
        status.enabled
          ? "Inicialização com o Windows ativada (modo bandeja)."
          : "Inicialização automática com o Windows removida."
      );
    } catch (err) {
      onNotify?.("error", `Falha ao atualizar autostart no Registro: ${String(err)}`);
    } finally {
      setTogglingAutostart(false);
    }
  };

  const addManualRule = (list: "allowlist" | "blocklist") => {
    const raw = list === "allowlist" ? allowInput : blockInput;
    const norm = normalizeRuleEntry(raw);
    if (!norm) return;
    dispatch({
      type: "PATCH_DRAFT",
      updater: (cur) => ({
        ...cur,
        [list]: appendUniqueRules(cur[list], [norm]),
      }),
    });
    if (list === "allowlist") setAllowInput("");
    else setBlockInput("");
  };

  const pendingSuggestion = snapshot?.pendingSuggestedGame ?? null;

  return (
    <section className="flex flex-1 flex-col overflow-hidden">
      {/* Cabeçalho e barra fixa de revisão / salvamento */}
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border-subtle bg-bg-surface px-5 py-3">
        <div>
          <div className="flex items-center gap-2">
            <h1 className="text-base font-semibold text-text-primary">Configurações</h1>
            {serverConfig && (
              <span className="rounded border border-border-subtle bg-bg-elevated px-2 py-0.5 font-mono text-[11px] tabular-nums text-text-secondary">
                Rev. #{serverConfig.revision}
              </span>
            )}
            {state.dirty && (
              <span className="rounded border border-amber-500/40 bg-amber-500/15 px-2 py-0.5 text-[11px] font-medium text-amber-200">
                Alterações não salvas
              </span>
            )}
          </div>
          <p className="mt-0.5 text-xs text-text-secondary">
            Edite pastas, vídeo, regras de detecção, mixagem de áudio, teste de microfone e atalhos
            globais com controle otimista de revisão.
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            onClick={() => void loadConfig(true)}
            disabled={loading || saving || !runtimeAvailable}
            className="inline-flex items-center gap-1.5 rounded-md border border-border-subtle bg-bg-elevated px-3 py-1.5 text-xs font-medium text-text-primary hover:border-accent/60 disabled:opacity-45"
          >
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} aria-hidden="true" />
            <span>{loading ? "Carregando..." : "Recarregar do núcleo"}</span>
          </button>

          <button
            type="button"
            onClick={() => dispatch({ type: "DISCARD_DRAFT" })}
            disabled={!state.dirty || saving}
            className="inline-flex items-center gap-1.5 rounded-md border border-border-subtle bg-bg-elevated px-3 py-1.5 text-xs font-medium text-text-secondary hover:text-text-primary disabled:opacity-40"
          >
            <RotateCcw className="h-3.5 w-3.5" aria-hidden="true" />
            <span>Descartar</span>
          </button>

          <button
            type="button"
            onClick={() => void handleSaveConfig()}
            disabled={!state.dirty || saving || !runtimeAvailable}
            className="inline-flex items-center gap-1.5 rounded-md bg-accent px-3.5 py-1.5 text-xs font-semibold text-white hover:bg-accent-hover disabled:opacity-45"
          >
            <Save className="h-3.5 w-3.5" aria-hidden="true" />
            <span>{saving ? "Salvando..." : "Salvar configurações"}</span>
          </button>
        </div>
      </div>

      {/* Corpo rolável */}
      <div className="flex-1 space-y-5 overflow-auto p-5">
        {!runtimeAvailable && (
          <div className="rounded-md border border-border-subtle bg-bg-surface px-4 py-3 text-xs text-text-secondary">
            Executando fora do runtime Tauri desktop. Os controles ficam disponíveis ao iniciar o{" "}
            <span className="font-mono text-text-primary">izanagi.exe</span>.
          </div>
        )}

        {loadError && (
          <div className="flex items-center gap-2 rounded-md border border-recording/50 bg-recording/10 px-3.5 py-2.5 text-xs text-red-200">
            <AlertTriangle className="h-4 w-4 shrink-0" aria-hidden="true" />
            <span>{loadError}</span>
          </div>
        )}

        {/* Aviso de evento config-changed com rascunho sujo preservado */}
        {state.externalRevisionNotice && (
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-md border border-amber-500/50 bg-amber-500/10 px-3.5 py-2.5 text-xs text-amber-100">
            <div className="flex items-center gap-2">
              <AlertTriangle className="h-4 w-4 shrink-0 text-amber-300" aria-hidden="true" />
              <span>{state.externalRevisionNotice}</span>
            </div>
            <button
              type="button"
              onClick={() => void loadConfig(true)}
              className="rounded border border-amber-400/50 bg-amber-500/20 px-2.5 py-1 text-[11px] font-medium text-amber-100 hover:bg-amber-500/30"
            >
              Descartar rascunho e recarregar
            </button>
          </div>
        )}

        {/* Conflito de revisão otimista (`expected_revision`) */}
        {state.revisionConflict && (
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-md border border-recording/60 bg-recording/15 px-3.5 py-2.5 text-xs text-red-100">
            <div className="flex items-center gap-2">
              <ShieldAlert className="h-4 w-4 shrink-0 text-red-300" aria-hidden="true" />
              <span>
                <strong>Conflito de revisão:</strong> {state.revisionConflict}. Recarregue a revisão
                atual antes de reaplicar suas alterações.
              </span>
            </div>
            <button
              type="button"
              onClick={() => void loadConfig(true)}
              className="rounded border border-red-400/50 bg-red-500/20 px-2.5 py-1 text-[11px] font-medium text-red-100 hover:bg-red-500/30"
            >
              Recarregar revisão atual
            </button>
          </div>
        )}

        {/* Recusa de troca de buffer_root com jobs/planos ativos */}
        {state.activeJobBufferError && (
          <div className="rounded-md border border-recording/60 bg-recording/15 px-3.5 py-2.5 text-xs text-red-100">
            <div className="flex items-center gap-2 font-semibold">
              <HardDrive className="h-4 w-4 shrink-0 text-red-300" aria-hidden="true" />
              <span>Troca da pasta do buffer bloqueada por exportação ou plano ativo</span>
            </div>
            <p className="mt-1 text-red-200/90">{state.activeJobBufferError.message}</p>
            {state.activeJobBufferError.jobIds.length > 0 && (
              <div className="mt-1.5 flex flex-wrap items-center gap-1.5 text-[11px]">
                <span className="text-red-200">IDs ativos impedindo a troca:</span>
                {state.activeJobBufferError.jobIds.map((id) => (
                  <span
                    key={id}
                    className="rounded border border-red-400/40 bg-red-500/20 px-1.5 py-0.5 font-mono"
                  >
                    #{id}
                  </span>
                ))}
              </div>
            )}
          </div>
        )}

        {state.saveError && (
          <div className="flex items-center gap-2 rounded-md border border-recording/50 bg-recording/10 px-3.5 py-2.5 text-xs text-red-200">
            <AlertTriangle className="h-4 w-4 shrink-0" aria-hidden="true" />
            <span>{state.saveError}</span>
          </div>
        )}

        {/* Indicador de impacto no pipeline ativo */}
        {state.dirty && (
          <div
            className={`flex items-center gap-2 rounded-md border px-3.5 py-2 text-xs ${
              pipelineImpact
                ? "border-amber-500/45 bg-amber-500/10 text-amber-100"
                : "border-emerald-500/40 bg-emerald-500/10 text-emerald-100"
            }`}
          >
            <Info className="h-4 w-4 shrink-0" aria-hidden="true" />
            <span>
              {pipelineImpact
                ? "As alterações pendentes afetam o pipeline de mídia ativo (pasta de buffer, vídeo, codec ou ativação do microfone) e reiniciarão a sessão de captura ao salvar."
                : "As alterações pendentes não exigem recriar o pipeline de mídia e serão aplicadas sem interromper a captura ativa."}
            </span>
          </div>
        )}

        {/* Banner de sugestão pendente de jogo */}
        {pendingSuggestion && (
          <div className="rounded-md border border-accent/60 bg-accent/10 p-4">
            <div className="flex flex-wrap items-center justify-between gap-3">
              <div className="flex items-start gap-2.5">
                <Gamepad2 className="mt-0.5 h-4 w-4 shrink-0 text-accent-hover" aria-hidden="true" />
                <div>
                  <div className="text-xs font-semibold text-text-primary">
                    Jogo sugerido detectado: {pendingSuggestion.display_name}
                  </div>
                  <div className="mt-0.5 font-mono text-[11px] text-text-secondary">
                    {pendingSuggestion.exe_key}
                    {pendingSuggestion.has_graphics_dll ? " · D3D/Vulkan" : ""}
                    {pendingSuggestion.has_audio_activity ? " · Áudio ativo" : ""}
                  </div>
                </div>
              </div>
              <div className="flex flex-wrap items-center gap-2">
                <button
                  type="button"
                  disabled={resolvingSuggestion}
                  onClick={() => void handleResolveSuggestion("allow_and_record")}
                  className="inline-flex items-center gap-1 rounded-md bg-accent px-2.5 py-1.5 text-xs font-medium text-white hover:bg-accent-hover disabled:opacity-50"
                >
                  <Check className="h-3.5 w-3.5" aria-hidden="true" />
                  <span>Confirmar e gravar</span>
                </button>
                <button
                  type="button"
                  disabled={resolvingSuggestion}
                  onClick={() => void handleResolveSuggestion("block")}
                  className="inline-flex items-center gap-1 rounded-md border border-recording/50 bg-recording/15 px-2.5 py-1.5 text-xs font-medium text-red-200 hover:bg-recording/25 disabled:opacity-50"
                >
                  <X className="h-3.5 w-3.5" aria-hidden="true" />
                  <span>Bloquear</span>
                </button>
                <button
                  type="button"
                  disabled={resolvingSuggestion}
                  onClick={() => void handleResolveSuggestion("ignore")}
                  className="rounded-md border border-border-subtle bg-bg-elevated px-2.5 py-1.5 text-xs text-text-secondary hover:text-text-primary disabled:opacity-50"
                >
                  Ignorar
                </button>
              </div>
            </div>
          </div>
        )}

        {draft && (
          <div className="grid gap-5 xl:grid-cols-2">
            {/* 1. Pastas e retenção */}
            <div className="rounded-md border border-border-subtle bg-bg-surface p-4">
              <div className="flex items-center gap-2 border-b border-border-subtle pb-2.5">
                <HardDrive className="h-4 w-4 text-accent-hover" aria-hidden="true" />
                <h2 className="text-xs font-semibold uppercase tracking-wider text-text-primary">
                  1. Pastas e retenção
                </h2>
              </div>

              <div className="mt-3.5 space-y-3.5 text-xs">
                <div>
                  <label className="block font-medium text-text-secondary" htmlFor="cfg-buffer-root">
                    Pasta do buffer circular (SSD/NVMe local recomendado)
                  </label>
                  <div className="mt-1 flex gap-2">
                    <input
                      id="cfg-buffer-root"
                      type="text"
                      value={draft.buffer_root}
                      onChange={(e) =>
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({ ...cur, buffer_root: e.target.value }),
                        })
                      }
                      className="flex-1 rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 font-mono text-xs text-text-primary"
                    />
                    <button
                      type="button"
                      disabled={dialogBusy || !runtimeAvailable}
                      onClick={() => void handlePickFolder("buffer_root")}
                      className="inline-flex items-center gap-1.5 rounded-md border border-border-subtle bg-bg-elevated px-3 py-1.5 text-xs font-medium text-text-primary hover:border-accent/60 disabled:opacity-45"
                    >
                      <FolderOpen className="h-3.5 w-3.5" aria-hidden="true" />
                      <span>Escolher</span>
                    </button>
                  </div>
                </div>

                <div>
                  <label className="block font-medium text-text-secondary" htmlFor="cfg-export-root">
                    Pasta padrão de exportação de clipes MP4
                  </label>
                  <div className="mt-1 flex gap-2">
                    <input
                      id="cfg-export-root"
                      type="text"
                      value={draft.export_root}
                      onChange={(e) =>
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({ ...cur, export_root: e.target.value }),
                        })
                      }
                      className="flex-1 rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 font-mono text-xs text-text-primary"
                    />
                    <button
                      type="button"
                      disabled={dialogBusy || !runtimeAvailable}
                      onClick={() => void handlePickFolder("export_root")}
                      className="inline-flex items-center gap-1.5 rounded-md border border-border-subtle bg-bg-elevated px-3 py-1.5 text-xs font-medium text-text-primary hover:border-accent/60 disabled:opacity-45"
                    >
                      <FolderOpen className="h-3.5 w-3.5" aria-hidden="true" />
                      <span>Escolher</span>
                    </button>
                  </div>
                </div>

                <div className="grid gap-3 sm:grid-cols-3">
                  <div>
                    <label
                      className="block font-medium text-text-secondary"
                      htmlFor="cfg-retention-min"
                    >
                      Retenção desejada (min)
                    </label>
                    <input
                      id="cfg-retention-min"
                      type="number"
                      min={1}
                      max={1440}
                      step={5}
                      value={Math.max(1, Math.round(draft.retention_secs / 60))}
                      onChange={(e) => {
                        const mins = Math.max(1, Math.min(1440, Number(e.target.value) || 1));
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({ ...cur, retention_secs: mins * 60 }),
                        });
                      }}
                      className="mt-1 w-full rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 font-mono tabular-nums text-text-primary"
                    />
                  </div>

                  <div>
                    <label className="block font-medium text-text-secondary" htmlFor="cfg-max-gb">
                      Teto do buffer (GB)
                    </label>
                    <input
                      id="cfg-max-gb"
                      type="number"
                      min={1}
                      max={2000}
                      step={1}
                      value={Math.max(1, Math.round(draft.max_buffer_bytes / GB_DECIMAL))}
                      onChange={(e) => {
                        const gb = Math.max(1, Math.min(2000, Number(e.target.value) || 1));
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({ ...cur, max_buffer_bytes: gb * GB_DECIMAL }),
                        });
                      }}
                      className="mt-1 w-full rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 font-mono tabular-nums text-text-primary"
                    />
                  </div>

                  <div>
                    <label
                      className="block font-medium text-text-secondary"
                      htmlFor="cfg-reserve-gb"
                    >
                      Reserva mínima livre (GB)
                    </label>
                    <input
                      id="cfg-reserve-gb"
                      type="number"
                      min={1}
                      max={500}
                      step={1}
                      value={Math.max(1, Math.round(draft.min_free_reserve_bytes / GB_DECIMAL))}
                      onChange={(e) => {
                        const gb = Math.max(1, Math.min(500, Number(e.target.value) || 1));
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({
                            ...cur,
                            min_free_reserve_bytes: gb * GB_DECIMAL,
                          }),
                        });
                      }}
                      className="mt-1 w-full rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 font-mono tabular-nums text-text-primary"
                    />
                  </div>
                </div>

                {/* Estimativa de orçamento em tempo real */}
                {storageEstimate && (
                  <div className="rounded-md border border-border-subtle bg-bg-elevated/60 p-3">
                    <div className="flex items-center justify-between text-[11px] font-medium text-text-secondary">
                      <span>Orçamento estimado de armazenamento</span>
                      <span className="font-mono tabular-nums text-text-primary">
                        {(storageEstimate.bytesPerSecond / 1_000_000).toFixed(2)} MB/s
                      </span>
                    </div>
                    <div className="mt-2 grid grid-cols-2 gap-2 text-[11px] sm:grid-cols-4">
                      <div>
                        <div className="text-text-secondary">Uso gerenciado</div>
                        <div className="font-mono tabular-nums text-text-primary">
                          {formatBytesPtBr(state.managedBytes)}
                        </div>
                      </div>
                      <div>
                        <div className="text-text-secondary">Livre no volume</div>
                        <div className="font-mono tabular-nums text-text-primary">
                          {formatBytesPtBr(state.freeVolumeBytes)}
                        </div>
                      </div>
                      <div>
                        <div className="text-text-secondary">Para {formatDurationShortPtBr(draft.retention_secs)}</div>
                        <div className="font-mono tabular-nums text-text-primary">
                          ~{storageEstimate.estimatedRetentionGb.toFixed(1)} GB
                        </div>
                      </div>
                      <div>
                        <div className="text-text-secondary">Duração efetiva</div>
                        <div className="font-mono tabular-nums text-text-primary">
                          ~{formatDurationShortPtBr(storageEstimate.effectiveDurationSecs)}
                        </div>
                      </div>
                    </div>
                    {storageEstimate.limitedByVolumeFree && (
                      <div className="mt-2 text-[11px] text-amber-300">
                        O espaço livre disponível no volume (descontada a reserva mínima) está
                        limitando o orçamento efetivo abaixo do teto configurado.
                      </div>
                    )}
                  </div>
                )}
              </div>
            </div>

            {/* 2. Vídeo e tempo */}
            <div className="rounded-md border border-border-subtle bg-bg-surface p-4">
              <div className="flex items-center gap-2 border-b border-border-subtle pb-2.5">
                <Sliders className="h-4 w-4 text-accent-hover" aria-hidden="true" />
                <h2 className="text-xs font-semibold uppercase tracking-wider text-text-primary">
                  2. Vídeo, codificação e tempos
                </h2>
              </div>

              <div className="mt-3.5 space-y-3.5 text-xs">
                <div className="grid gap-3 sm:grid-cols-2">
                  <div>
                    <label className="block font-medium text-text-secondary" htmlFor="cfg-res-preset">
                      Resolução máxima
                    </label>
                    <select
                      id="cfg-res-preset"
                      value={`${draft.max_width}x${draft.max_height}`}
                      onChange={(e) => {
                        const [w, h] = e.target.value.split("x").map(Number);
                        if (w && h) {
                          dispatch({
                            type: "PATCH_DRAFT",
                            updater: (cur) => ({ ...cur, max_width: w, max_height: h }),
                          });
                        }
                      }}
                      className="mt-1 w-full rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 text-xs text-text-primary"
                    >
                      {RESOLUTION_PRESETS.map((preset) => (
                        <option key={preset.label} value={`${preset.width}x${preset.height}`}>
                          {preset.label}
                        </option>
                      ))}
                      {!RESOLUTION_PRESETS.some(
                        (p) => p.width === draft.max_width && p.height === draft.max_height
                      ) && (
                        <option value={`${draft.max_width}x${draft.max_height}`}>
                          Personalizada ({draft.max_width}×{draft.max_height})
                        </option>
                      )}
                    </select>
                  </div>

                  <div>
                    <label className="block font-medium text-text-secondary" htmlFor="cfg-fps">
                      Taxa de quadros (FPS)
                    </label>
                    <div className="mt-1 flex gap-2">
                      {FPS_PRESETS.map((fpsVal) => (
                        <button
                          key={fpsVal}
                          type="button"
                          onClick={() =>
                            dispatch({
                              type: "PATCH_DRAFT",
                              updater: (cur) => ({ ...cur, fps: fpsVal }),
                            })
                          }
                          className={`flex-1 rounded-md border px-3 py-1.5 font-mono text-xs font-medium ${
                            draft.fps === fpsVal
                              ? "border-accent bg-accent/20 text-blue-100"
                              : "border-border-subtle bg-bg-base text-text-secondary hover:text-text-primary"
                          }`}
                        >
                          {fpsVal} fps
                        </button>
                      ))}
                    </div>
                  </div>
                </div>

                <div className="grid gap-3 sm:grid-cols-2">
                  <div>
                    <label
                      className="flex items-center justify-between font-medium text-text-secondary"
                      htmlFor="cfg-vbitrate"
                    >
                      <span>Bitrate de vídeo (H.264)</span>
                      <span className="font-mono tabular-nums text-text-primary">
                        {(draft.video_bitrate_bps / 1_000_000).toFixed(1)} Mbit/s
                      </span>
                    </label>
                    <input
                      id="cfg-vbitrate"
                      type="range"
                      min={2}
                      max={40}
                      step={1}
                      value={Math.round(draft.video_bitrate_bps / 1_000_000)}
                      onChange={(e) => {
                        const mbps = Number(e.target.value);
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({
                            ...cur,
                            video_bitrate_bps: mbps * 1_000_000,
                          }),
                        });
                      }}
                      className="mt-1.5 w-full accent-accent"
                    />
                  </div>

                  <div>
                    <label
                      className="block font-medium text-text-secondary"
                      htmlFor="cfg-aac-bitrate"
                    >
                      Bitrate de áudio AAC (por faixa)
                    </label>
                    <select
                      id="cfg-aac-bitrate"
                      value={draft.aac_bitrate_bps}
                      onChange={(e) =>
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({
                            ...cur,
                            aac_bitrate_bps: Number(e.target.value),
                          }),
                        })
                      }
                      className="mt-1 w-full rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 font-mono text-xs text-text-primary"
                    >
                      {AAC_BITRATE_PRESETS.map((bps) => (
                        <option key={bps} value={bps}>
                          {Math.round(bps / 1000)} kbit/s
                        </option>
                      ))}
                    </select>
                  </div>
                </div>

                <div className="grid gap-3 sm:grid-cols-2">
                  <div>
                    <label
                      className="block font-medium text-text-secondary"
                      htmlFor="cfg-stability-ms"
                    >
                      Estabilidade mínima da janela (ms)
                    </label>
                    <input
                      id="cfg-stability-ms"
                      type="number"
                      min={250}
                      max={10000}
                      step={50}
                      value={draft.stability_ms}
                      onChange={(e) =>
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({
                            ...cur,
                            stability_ms: Math.max(250, Math.min(10000, Number(e.target.value) || 750)),
                          }),
                        })
                      }
                      className="mt-1 w-full rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 font-mono tabular-nums text-text-primary"
                    />
                  </div>

                  <div>
                    <label
                      className="block font-medium text-text-secondary"
                      htmlFor="cfg-pause-release-ms"
                    >
                      Liberação de GPU em pausa (ms)
                    </label>
                    <input
                      id="cfg-pause-release-ms"
                      type="number"
                      min={1000}
                      max={600000}
                      step={1000}
                      value={draft.pause_resource_release_ms}
                      onChange={(e) =>
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({
                            ...cur,
                            pause_resource_release_ms: Math.max(
                              1000,
                              Math.min(600000, Number(e.target.value) || 10000)
                            ),
                          }),
                        })
                      }
                      className="mt-1 w-full rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 font-mono tabular-nums text-text-primary"
                    />
                  </div>
                </div>

                <div className="space-y-2 border-t border-border-subtle pt-3">
                  <label className="flex cursor-pointer items-start gap-2.5">
                    <input
                      type="checkbox"
                      checked={draft.ultrawide_16_9_crop}
                      onChange={(e) =>
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({
                            ...cur,
                            ultrawide_16_9_crop: e.target.checked,
                          }),
                        })
                      }
                      className="mt-0.5 accent-accent"
                    />
                    <span>
                      <strong className="text-text-primary">Recorte 16:9 para monitores ultrawide</strong>
                      <span className="block text-[11px] text-text-secondary">
                        Centraliza o quadro 16:9 em janelas mais largas que 16:9 em vez de aplicar
                        letterbox.
                      </span>
                    </span>
                  </label>

                  <label className="flex cursor-pointer items-start gap-2.5">
                    <input
                      type="checkbox"
                      checked={draft.allow_software_h264}
                      onChange={(e) =>
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({
                            ...cur,
                            allow_software_h264: e.target.checked,
                          }),
                        })
                      }
                      className="mt-0.5 accent-accent"
                    />
                    <span>
                      <strong className="text-text-primary">
                        Permitir fallback H.264 por software (opt-in)
                      </strong>
                      <span className="block text-[11px] text-text-secondary">
                        Desativado por padrão. Use apenas se a GPU não possuir encoder NVENC/AMF/QSV
                        disponível (maior uso de CPU).
                      </span>
                    </span>
                  </label>
                </div>
              </div>
            </div>

            {/* 3. Detecção de jogos */}
            <div className="rounded-md border border-border-subtle bg-bg-surface p-4">
              <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border-subtle pb-2.5">
                <div className="flex items-center gap-2">
                  <Gamepad2 className="h-4 w-4 text-accent-hover" aria-hidden="true" />
                  <h2 className="text-xs font-semibold uppercase tracking-wider text-text-primary">
                    3. Detecção de jogos
                  </h2>
                </div>
                <div className="flex items-center gap-2">
                  <button
                    type="button"
                    disabled={dialogBusy || !runtimeAvailable}
                    onClick={() => void handlePickGames()}
                    className="inline-flex items-center gap-1 rounded-md border border-border-subtle bg-bg-elevated px-2.5 py-1 text-[11px] font-medium text-text-primary hover:border-accent/60 disabled:opacity-45"
                  >
                    <Plus className="h-3 w-3" aria-hidden="true" />
                    <span>Adicionar .exe</span>
                  </button>
                  <button
                    type="button"
                    disabled={!runtimeAvailable}
                    onClick={() => void handleLoadOpenWindows()}
                    className="inline-flex items-center gap-1 rounded-md border border-border-subtle bg-bg-elevated px-2.5 py-1 text-[11px] font-medium text-text-primary hover:border-accent/60 disabled:opacity-45"
                  >
                    <AppWindow className="h-3 w-3" aria-hidden="true" />
                    <span>Janelas abertas</span>
                  </button>
                </div>
              </div>

              <div className="mt-3.5 space-y-3.5 text-xs">
                <label className="flex cursor-pointer items-start gap-2.5">
                  <input
                    type="checkbox"
                    checked={draft.strict_mode}
                    onChange={(e) =>
                      dispatch({
                        type: "PATCH_DRAFT",
                        updater: (cur) => ({ ...cur, strict_mode: e.target.checked }),
                      })
                    }
                    className="mt-0.5 accent-accent"
                  />
                  <span>
                    <strong className="text-text-primary">Modo estrito de detecção</strong>
                    <span className="block text-[11px] text-text-secondary">
                      Quando ativo, grava somente executáveis listados na Allowlist ou já confirmados
                      no catálogo local (sem sugestões heurísticas).
                    </span>
                  </span>
                </label>

                {/* Seletor de janelas abertas */}
                {showWindowPicker && (
                  <div className="rounded-md border border-border-subtle bg-bg-elevated/70 p-3">
                    <div className="flex items-center justify-between">
                      <span className="text-[11px] font-semibold text-text-primary">
                        Janelas abertas no Windows
                      </span>
                      <div className="flex items-center gap-2">
                        <button
                          type="button"
                          onClick={() => void handleLoadOpenWindows()}
                          className="text-[11px] text-accent-hover hover:underline"
                        >
                          {loadingWindows ? "Atualizando..." : "Atualizar"}
                        </button>
                        <button
                          type="button"
                          onClick={() => setShowWindowPicker(false)}
                          className="text-text-secondary hover:text-text-primary"
                          aria-label="Fechar lista de janelas"
                        >
                          <X className="h-3.5 w-3.5" aria-hidden="true" />
                        </button>
                      </div>
                    </div>
                    {openWindows.length === 0 ? (
                      <p className="mt-2 text-[11px] text-text-secondary">
                        {loadingWindows
                          ? "Enumerando janelas visíveis..."
                          : "Nenhuma janela elegível encontrada no momento."}
                      </p>
                    ) : (
                      <ul className="mt-2 max-h-40 space-y-1.5 overflow-auto">
                        {openWindows.map((win) => (
                          <li
                            key={`${win.exePath}-${win.title}`}
                            className="flex items-center justify-between gap-2 rounded border border-border-subtle bg-bg-base px-2.5 py-1.5"
                          >
                            <div className="min-w-0">
                              <div className="truncate text-[11px] font-medium text-text-primary">
                                {win.title}
                              </div>
                              <div className="truncate font-mono text-[10px] text-text-secondary">
                                {win.exePath || win.exeName}
                              </div>
                            </div>
                            <div className="flex shrink-0 gap-1">
                              <button
                                type="button"
                                onClick={() =>
                                  dispatch({
                                    type: "PATCH_DRAFT",
                                    updater: (cur) => ({
                                      ...cur,
                                      allowlist: appendUniqueRules(cur.allowlist, [
                                        win.exePath || win.exeName,
                                      ]),
                                    }),
                                  })
                                }
                                className="rounded border border-accent/50 bg-accent/15 px-2 py-0.5 text-[10px] font-medium text-blue-100 hover:bg-accent/25"
                              >
                                + Allowlist
                              </button>
                              <button
                                type="button"
                                onClick={() =>
                                  dispatch({
                                    type: "PATCH_DRAFT",
                                    updater: (cur) => ({
                                      ...cur,
                                      blocklist: appendUniqueRules(cur.blocklist, [
                                        win.exePath || win.exeName,
                                      ]),
                                    }),
                                  })
                                }
                                className="rounded border border-recording/50 bg-recording/15 px-2 py-0.5 text-[10px] font-medium text-red-200 hover:bg-recording/25"
                              >
                                + Blocklist
                              </button>
                            </div>
                          </li>
                        ))}
                      </ul>
                    )}
                  </div>
                )}

                {/* Allowlist */}
                <div>
                  <div className="flex items-center justify-between">
                    <span className="font-medium text-text-primary">
                      Allowlist ({draft.allowlist.length})
                    </span>
                    <span className="text-[11px] text-text-secondary">
                      Caminho do .exe ou <code className="font-mono">uwp:&lt;pacote&gt;</code>
                    </span>
                  </div>
                  <div className="mt-1 flex gap-2">
                    <input
                      type="text"
                      placeholder="Ex.: c:\\games\\meu_jogo.exe ou uwp:microsoft.minecraftuwp"
                      value={allowInput}
                      onChange={(e) => setAllowInput(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") {
                          e.preventDefault();
                          addManualRule("allowlist");
                        }
                      }}
                      className="flex-1 rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 font-mono text-xs text-text-primary"
                    />
                    <button
                      type="button"
                      onClick={() => addManualRule("allowlist")}
                      className="rounded-md border border-border-subtle bg-bg-elevated px-2.5 py-1.5 text-xs font-medium text-text-primary hover:border-accent/60"
                    >
                      Adicionar
                    </button>
                  </div>
                  {draft.allowlist.length > 0 && (
                    <ul className="mt-2 max-h-28 space-y-1 overflow-auto">
                      {draft.allowlist.map((entry) => (
                        <li
                          key={entry}
                          className="flex items-center justify-between gap-2 rounded border border-border-subtle bg-bg-base px-2.5 py-1 font-mono text-[11px]"
                        >
                          <span className="truncate text-text-primary" title={entry}>
                            {entry}
                          </span>
                          <button
                            type="button"
                            onClick={() =>
                              dispatch({
                                type: "PATCH_DRAFT",
                                updater: (cur) => ({
                                  ...cur,
                                  allowlist: removeRule(cur.allowlist, entry),
                                }),
                              })
                            }
                            className="text-text-secondary hover:text-recording"
                            aria-label={`Remover ${entry} da allowlist`}
                          >
                            <Trash2 className="h-3.5 w-3.5" aria-hidden="true" />
                          </button>
                        </li>
                      ))}
                    </ul>
                  )}
                </div>

                {/* Blocklist */}
                <div>
                  <div className="flex items-center justify-between">
                    <span className="font-medium text-text-primary">
                      Blocklist ({draft.blocklist.length})
                    </span>
                    <span className="text-[11px] text-amber-300">
                      Precedência absoluta sobre Allowlist e catálogo
                    </span>
                  </div>
                  <div className="mt-1 flex gap-2">
                    <input
                      type="text"
                      placeholder="Ex.: discord.exe ou caminho completo"
                      value={blockInput}
                      onChange={(e) => setBlockInput(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") {
                          e.preventDefault();
                          addManualRule("blocklist");
                        }
                      }}
                      className="flex-1 rounded-md border border-border-subtle bg-bg-base px-2.5 py-1.5 font-mono text-xs text-text-primary"
                    />
                    <button
                      type="button"
                      onClick={() => addManualRule("blocklist")}
                      className="rounded-md border border-border-subtle bg-bg-elevated px-2.5 py-1.5 text-xs font-medium text-text-primary hover:border-accent/60"
                    >
                      Adicionar
                    </button>
                  </div>
                  {draft.blocklist.length > 0 && (
                    <ul className="mt-2 max-h-28 space-y-1 overflow-auto">
                      {draft.blocklist.map((entry) => (
                        <li
                          key={entry}
                          className="flex items-center justify-between gap-2 rounded border border-border-subtle bg-bg-base px-2.5 py-1 font-mono text-[11px]"
                        >
                          <span className="truncate text-text-primary" title={entry}>
                            {entry}
                          </span>
                          <button
                            type="button"
                            onClick={() =>
                              dispatch({
                                type: "PATCH_DRAFT",
                                updater: (cur) => ({
                                  ...cur,
                                  blocklist: removeRule(cur.blocklist, entry),
                                }),
                              })
                            }
                            className="text-text-secondary hover:text-recording"
                            aria-label={`Remover ${entry} da blocklist`}
                          >
                            <Trash2 className="h-3.5 w-3.5" aria-hidden="true" />
                          </button>
                        </li>
                      ))}
                    </ul>
                  )}
                </div>

                {/* Catálogo local */}
                {draft.known_catalog.length > 0 && (
                  <div className="border-t border-border-subtle pt-2.5">
                    <div className="text-[11px] font-medium text-text-secondary">
                      Jogos confirmados no catálogo local ({draft.known_catalog.length})
                    </div>
                    <ul className="mt-1.5 max-h-24 space-y-1 overflow-auto">
                      {draft.known_catalog.map((item) => (
                        <li
                          key={item.exe_key}
                          className="flex items-center justify-between gap-2 rounded border border-border-subtle bg-bg-base px-2.5 py-1 text-[11px]"
                        >
                          <span className="truncate">
                            <strong className="text-text-primary">{item.display_name}</strong>{" "}
                            <span className="font-mono text-text-secondary">({item.exe_key})</span>
                          </span>
                          <button
                            type="button"
                            onClick={() =>
                              dispatch({
                                type: "PATCH_DRAFT",
                                updater: (cur) => ({
                                  ...cur,
                                  known_catalog: cur.known_catalog.filter(
                                    (c) => c.exe_key !== item.exe_key
                                  ),
                                }),
                              })
                            }
                            className="text-text-secondary hover:text-recording"
                            aria-label={`Remover ${item.display_name} do catálogo`}
                          >
                            <Trash2 className="h-3.5 w-3.5" aria-hidden="true" />
                          </button>
                        </li>
                      ))}
                    </ul>
                  </div>
                )}
              </div>
            </div>

            {/* 4. Comportamento */}
            <div className="rounded-md border border-border-subtle bg-bg-surface p-4">
              <div className="flex items-center gap-2 border-b border-border-subtle pb-2.5">
                <Info className="h-4 w-4 text-accent-hover" aria-hidden="true" />
                <h2 className="text-xs font-semibold uppercase tracking-wider text-text-primary">
                  4. Comportamento de captura e pausa
                </h2>
              </div>

              <div className="mt-3.5 space-y-3 text-xs">
                <label className="flex cursor-pointer items-start gap-2.5">
                  <input
                    type="checkbox"
                    checked={draft.auto_record_on_start}
                    onChange={(e) =>
                      dispatch({
                        type: "PATCH_DRAFT",
                        updater: (cur) => ({ ...cur, auto_record_on_start: e.target.checked }),
                      })
                    }
                    className="mt-0.5 accent-accent"
                  />
                  <span>
                    <strong className="text-text-primary">
                      Armar detecção automaticamente ao iniciar o Izanagi
                    </strong>
                    <span className="block text-[11px] text-text-secondary">
                      Quando desativado, o aplicativo inicia pronto na bandeja mas aguarda você
                      ativar a captura manualmente.
                    </span>
                  </span>
                </label>

                <label className="flex cursor-pointer items-start gap-2.5">
                  <input
                    type="checkbox"
                    checked={draft.pause_when_minimized}
                    onChange={(e) =>
                      dispatch({
                        type: "PATCH_DRAFT",
                        updater: (cur) => ({ ...cur, pause_when_minimized: e.target.checked }),
                      })
                    }
                    className="mt-0.5 accent-accent"
                  />
                  <span>
                    <strong className="text-text-primary">Pausar quando o jogo for minimizado</strong>
                    <span className="block text-[11px] text-text-secondary">
                      Sela o trecho atual em pausa e libera a GPU após o prazo configurado.
                    </span>
                  </span>
                </label>

                <label className="flex cursor-pointer items-start gap-2.5">
                  <input
                    type="checkbox"
                    checked={draft.pause_on_focus_loss}
                    onChange={(e) =>
                      dispatch({
                        type: "PATCH_DRAFT",
                        updater: (cur) => ({ ...cur, pause_on_focus_loss: e.target.checked }),
                      })
                    }
                    className="mt-0.5 accent-accent"
                  />
                  <span>
                    <strong className="text-text-primary">
                      Pausar ao perder foco (Alt-Tab sem minimizar)
                    </strong>
                    <span className="block text-[11px] text-text-secondary">
                      Desativado por padrão: a captura WGC por janela continua gravando o jogo em
                      segundo plano durante Alt-Tab rápido.
                    </span>
                  </span>
                </label>
              </div>
            </div>

            {/* 5. Áudio e VU Meter */}
            <div className="rounded-md border border-border-subtle bg-bg-surface p-4 xl:col-span-2">
              <div className="flex items-center gap-2 border-b border-border-subtle pb-2.5">
                <Volume2 className="h-4 w-4 text-accent-hover" aria-hidden="true" />
                <h2 className="text-xs font-semibold uppercase tracking-wider text-text-primary">
                  5. Áudio (4 faixas AAC + teste de microfone)
                </h2>
              </div>

              <div className="mt-3.5 grid gap-4 lg:grid-cols-2">
                <div className="space-y-3 text-xs">
                  {(
                    [
                      {
                        label: "Jogo (loopback do processo)",
                        gainKey: "game_gain",
                        mutedKey: "game_muted",
                      },
                      {
                        label: "Discord / Chat de voz",
                        gainKey: "discord_gain",
                        mutedKey: "discord_muted",
                      },
                      {
                        label: "Microfone",
                        gainKey: "mic_gain",
                        mutedKey: "mic_muted",
                      },
                    ] as const
                  ).map((channel) => {
                    const gain = draft.audio[channel.gainKey];
                    const muted = draft.audio[channel.mutedKey];
                    return (
                      <div
                        key={channel.gainKey}
                        className="rounded-md border border-border-subtle bg-bg-elevated/50 p-3"
                      >
                        <div className="flex items-center justify-between gap-2">
                          <span className="font-medium text-text-primary">{channel.label}</span>
                          <div className="flex items-center gap-2">
                            <span className="font-mono tabular-nums text-text-secondary">
                              {Math.round(gain * 100)}%
                            </span>
                            <button
                              type="button"
                              onClick={() =>
                                dispatch({
                                  type: "PATCH_DRAFT",
                                  updater: (cur) => ({
                                    ...cur,
                                    audio: {
                                      ...cur.audio,
                                      [channel.mutedKey]: !muted,
                                    },
                                  }),
                                })
                              }
                              className={`inline-flex items-center gap-1 rounded border px-2 py-0.5 text-[11px] ${
                                muted
                                  ? "border-recording/50 bg-recording/15 text-red-200"
                                  : "border-border-subtle bg-bg-base text-text-secondary hover:text-text-primary"
                              }`}
                            >
                              {muted ? (
                                <>
                                  <VolumeX className="h-3 w-3" aria-hidden="true" />
                                  <span>Mudo</span>
                                </>
                              ) : (
                                <>
                                  <Volume2 className="h-3 w-3" aria-hidden="true" />
                                  <span>Ativo</span>
                                </>
                              )}
                            </button>
                          </div>
                        </div>
                        <input
                          type="range"
                          min={0}
                          max={200}
                          step={5}
                          aria-label={`Ganho de ${channel.label}`}
                          value={Math.round(gain * 100)}
                          onChange={(e) => {
                            const nextGain = Number(e.target.value) / 100;
                            dispatch({
                              type: "PATCH_DRAFT",
                              updater: (cur) => ({
                                ...cur,
                                audio: {
                                  ...cur.audio,
                                  [channel.gainKey]: nextGain,
                                },
                              }),
                            });
                          }}
                          className="mt-2 w-full accent-accent"
                        />
                      </div>
                    );
                  })}

                  <label className="flex cursor-pointer items-start gap-2.5 rounded-md border border-border-subtle bg-bg-base p-3">
                    <input
                      type="checkbox"
                      checked={draft.audio.microphone_enabled}
                      onChange={(e) =>
                        dispatch({
                          type: "PATCH_DRAFT",
                          updater: (cur) => ({
                            ...cur,
                            audio: {
                              ...cur.audio,
                              microphone_enabled: e.target.checked,
                            },
                          }),
                        })
                      }
                      className="mt-0.5 accent-accent"
                    />
                    <span>
                      <strong className="text-text-primary">
                        Gravar microfone nas sessões (opt-in explícito)
                      </strong>
                      <span className="block text-[11px] text-text-secondary">
                        Quando desativado, a faixa de microfone fica em silêncio na gravação e o
                        dispositivo só é aberto se você clicar em "Testar microfone".
                      </span>
                    </span>
                  </label>
                </div>

                {/* VU Meter sob demanda */}
                <div className="flex flex-col justify-between gap-3">
                  <MicVuMeter
                    draftGain={draft.audio.mic_gain}
                    draftMuted={draft.audio.mic_muted}
                    microphoneEnabled={draft.audio.microphone_enabled}
                    runtimeAvailable={runtimeAvailable}
                  />
                  <div className="rounded-md border border-border-subtle bg-bg-base px-3 py-2.5 text-[11px] text-text-secondary">
                    O Izanagi grava até 4 faixas AAC independentes (Mix, Jogo, Discord e Microfone)
                    com compensação de priming na remuxagem. O player reproduz a faixa Mix, enquanto
                    exportações no modo <strong className="text-text-primary">Edição</strong>{" "}
                    preservam as trilhas separadas.
                  </div>
                </div>
              </div>
            </div>

            {/* 6. Sistema e atalhos */}
            <div className="rounded-md border border-border-subtle bg-bg-surface p-4 xl:col-span-2">
              <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border-subtle pb-2.5">
                <div className="flex items-center gap-2">
                  <Keyboard className="h-4 w-4 text-accent-hover" aria-hidden="true" />
                  <h2 className="text-xs font-semibold uppercase tracking-wider text-text-primary">
                    6. Sistema, autostart e atalhos globais
                  </h2>
                </div>
                <div className="flex items-center gap-2">
                  <button
                    type="button"
                    onClick={() =>
                      dispatch({
                        type: "UPDATE_SHORTCUT_DRAFT",
                        bindings: defaultShortcutBindings(),
                      })
                    }
                    className="rounded-md border border-border-subtle bg-bg-elevated px-2.5 py-1 text-[11px] text-text-secondary hover:text-text-primary"
                  >
                    Restaurar padrão
                  </button>
                  <button
                    type="button"
                    disabled={!state.shortcutsDirty || savingShortcuts || !runtimeAvailable}
                    onClick={() => void handleSaveShortcuts()}
                    className="rounded-md bg-accent px-3 py-1 text-[11px] font-semibold text-white hover:bg-accent-hover disabled:opacity-45"
                  >
                    {savingShortcuts ? "Aplicando..." : "Aplicar atalhos"}
                  </button>
                </div>
              </div>

              <div className="mt-3.5 grid gap-4 lg:grid-cols-2 text-xs">
                {/* Atalhos globais */}
                <div className="space-y-2">
                  {state.draftShortcuts.map((binding) => {
                    const isCapturing = capturingAction === binding.action;
                    return (
                      <div
                        key={binding.action}
                        className="flex items-center justify-between gap-3 rounded-md border border-border-subtle bg-bg-elevated/50 px-3 py-2"
                      >
                        <div>
                          <div className="font-medium text-text-primary">
                            {translateShortcutActionPtBr(binding.action)}
                          </div>
                          <div className="font-mono text-[11px] text-text-secondary">
                            {isCapturing
                              ? "Pressione a nova combinação (Esc cancela)..."
                              : binding.label}
                          </div>
                        </div>
                        <button
                          type="button"
                          onClick={() => {
                            setCaptureHint(null);
                            setCapturingAction(isCapturing ? null : binding.action);
                          }}
                          className={`rounded-md border px-2.5 py-1 text-[11px] font-medium ${
                            isCapturing
                              ? "border-accent bg-accent/20 text-blue-100"
                              : "border-border-subtle bg-bg-base text-text-primary hover:border-accent/60"
                          }`}
                        >
                          {isCapturing ? "Cancelar" : "Alterar"}
                        </button>
                      </div>
                    );
                  })}

                  {captureHint && (
                    <div className="rounded border border-amber-500/40 bg-amber-500/10 px-2.5 py-1.5 text-[11px] text-amber-200">
                      {captureHint}
                    </div>
                  )}

                  {state.shortcutError && (
                    <div className="rounded border border-recording/50 bg-recording/10 px-2.5 py-1.5 text-[11px] text-red-200">
                      {state.shortcutError}
                    </div>
                  )}
                </div>

                {/* Inicialização com o Windows (estado real do Registro) */}
                <div className="rounded-md border border-border-subtle bg-bg-elevated/50 p-3.5">
                  <div className="flex items-start justify-between gap-3">
                    <div>
                      <div className="font-semibold text-text-primary">
                        Iniciar com o Windows (modo bandeja)
                      </div>
                      <p className="mt-1 text-[11px] text-text-secondary">
                        Registra <code className="font-mono">izanagi.exe --tray</code> em{" "}
                        <code className="font-mono">HKCU\...\Run</code> sem precisar de privilégios
                        de administrador.
                      </p>
                    </div>
                    <button
                      type="button"
                      disabled={togglingAutostart || !runtimeAvailable}
                      onClick={() => void handleToggleAutostart(!state.autostart?.enabled)}
                      className={`shrink-0 rounded-md border px-3 py-1.5 text-xs font-medium disabled:opacity-45 ${
                        state.autostart?.enabled
                          ? "border-emerald-500/50 bg-emerald-500/15 text-emerald-200 hover:bg-emerald-500/25"
                          : "border-border-subtle bg-bg-base text-text-primary hover:border-accent/60"
                      }`}
                    >
                      {togglingAutostart
                        ? "Atualizando..."
                        : state.autostart?.enabled
                          ? "Ativado"
                          : "Desativado"}
                    </button>
                  </div>

                  {state.autostart?.registered_command && (
                    <div className="mt-2.5 rounded border border-border-subtle bg-bg-base px-2.5 py-1.5 font-mono text-[10px] text-text-secondary break-all">
                      Registro atual: {state.autostart.registered_command}
                    </div>
                  )}

                  {state.autostart?.enabled && !state.autostart.path_matches_current_exe && (
                    <div className="mt-2.5 flex items-start justify-between gap-2 rounded border border-amber-500/50 bg-amber-500/10 px-2.5 py-2 text-[11px] text-amber-100">
                      <span>
                        O caminho registrado no Windows aponta para outro local (o executável
                        portátil pode ter sido movido).
                      </span>
                      <button
                        type="button"
                        disabled={togglingAutostart}
                        onClick={() => void handleToggleAutostart(true)}
                        className="shrink-0 rounded border border-amber-400/50 bg-amber-500/20 px-2 py-0.5 text-[10px] font-medium text-amber-100 hover:bg-amber-500/30"
                      >
                        Atualizar caminho
                      </button>
                    </div>
                  )}
                </div>
              </div>
            </div>
          </div>
        )}
      </div>
    </section>
  );
}
