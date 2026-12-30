import {
  translateExportStatePtBr,
  type ExportItemDto,
  type ExportOutputFileDto,
} from "../bridge/types";

export const ALL_EXPORT_STATES = [
  "planning",
  "awaiting_tail",
  "queued",
  "remuxing",
  "local_ready",
  "failed",
  "cancelled",
] as const;

export type ExportStateKey = (typeof ALL_EXPORT_STATES)[number];

export type ExportsFilterKind = "all" | "active" | "ready" | "issues";

export interface ExportStateMeta {
  state: string;
  label: string;
  progressPercent: number;
  isIndeterminate: boolean;
  isCancellable: boolean;
  isTerminal: boolean;
  tone: "accent" | "success" | "warning" | "error" | "neutral";
}

export function getExportStateMeta(state: string): ExportStateMeta {
  const label = translateExportStatePtBr(state);
  switch (state) {
    case "planning":
      return {
        state,
        label,
        progressPercent: 15,
        isIndeterminate: true,
        isCancellable: true,
        isTerminal: false,
        tone: "accent",
      };
    case "awaiting_tail":
      return {
        state,
        label,
        progressPercent: 35,
        isIndeterminate: true,
        isCancellable: true,
        isTerminal: false,
        tone: "warning",
      };
    case "queued":
      return {
        state,
        label,
        progressPercent: 50,
        isIndeterminate: false,
        isCancellable: true,
        isTerminal: false,
        tone: "accent",
      };
    case "remuxing":
      return {
        state,
        label,
        progressPercent: 78,
        isIndeterminate: true,
        isCancellable: true,
        isTerminal: false,
        tone: "accent",
      };
    case "local_ready":
      return {
        state,
        label,
        progressPercent: 100,
        isIndeterminate: false,
        isCancellable: false,
        isTerminal: true,
        tone: "success",
      };
    case "failed":
      return {
        state,
        label,
        progressPercent: 100,
        isIndeterminate: false,
        isCancellable: false,
        isTerminal: true,
        tone: "error",
      };
    case "cancelled":
      return {
        state,
        label,
        progressPercent: 0,
        isIndeterminate: false,
        isCancellable: false,
        isTerminal: true,
        tone: "neutral",
      };
    default:
      return {
        state,
        label,
        progressPercent: 0,
        isIndeterminate: false,
        isCancellable: false,
        isTerminal: true,
        tone: "neutral",
      };
  }
}

export function translateExportModePtBr(mode: string): string {
  return mode === "editing" ? "Para Edição (vídeo + 3 faixas)" : "Mixado (vídeo + Mix)";
}

export function translateExportStrategyPtBr(
  strategy: string | undefined,
  fileCount: number
): string {
  if (strategy === "split_by_run_no" || fileCount > 1) {
    return "Divisão por retomada (SplitByRunNo)";
  }
  return "Compactação com elst (CompactWithElst)";
}

/**
 * Descreve `upload_state` separadamente do resultado local, sem jamais oferecer botão
 * ou fluxo falso de envio enquanto não houver integração funcional de Google Drive (Spec §6.4).
 */
export function translateUploadStatePtBr(uploadState: string | undefined): {
  label: string;
  showRemoteDetail: boolean;
} {
  const norm = (uploadState ?? "off").trim().toLowerCase();
  switch (norm) {
    case "off":
    case "":
      return { label: "Envio remoto: desativado (somente local)", showRemoteDetail: false };
    case "pending":
      return { label: "Envio remoto: pendente", showRemoteDetail: true };
    case "uploading":
      return { label: "Envio remoto: enviando", showRemoteDetail: true };
    case "sharing":
      return { label: "Envio remoto: compartilhando", showRemoteDetail: true };
    case "shared":
      return { label: "Envio remoto: compartilhado", showRemoteDetail: true };
    case "private":
      return { label: "Envio remoto: privado na nuvem", showRemoteDetail: true };
    case "retry":
      return { label: "Envio remoto: aguardando nova tentativa", showRemoteDetail: true };
    case "auth":
      return { label: "Envio remoto: autenticação pendente", showRemoteDetail: true };
    case "cancelled":
      return { label: "Envio remoto: cancelado", showRemoteDetail: true };
    default:
      return { label: `Envio remoto: ${norm}`, showRemoteDetail: true };
  }
}

export function translateExportErrorPtBr(errorCode: string | null | undefined): string | null {
  if (!errorCode) return null;
  switch (errorCode) {
    case "expired":
      return "Trechos do buffer expiraram pelo limite de retenção antes do remux.";
    case "incompatible_multi_run":
      return "Seleção atravessa perda de mídia ou troca de dispositivo; use divisão por retomada (SplitByRunNo).";
    case "output_exists":
      return "Arquivo de destino já existe em disco.";
    case "invalid_range":
      return "Intervalo selecionado inválido ou sem amostras disponíveis.";
    case "persist_output_paths_failed":
      return "Falha ao persistir a lista de arquivos gerados no índice SQLite.";
    case "cancelled":
      return "Exportação cancelada pelo usuário ou durante encerramento.";
    case "remux_failed":
      return "Falha no remux MP4 dos segmentos selecionados.";
    case "tail_incomplete":
      return "Cauda aberta do Salvar últimos 30 s não pôde ser concluída integralmente.";
    default:
      return `Erro de exportação (${errorCode}).`;
  }
}

/**
 * Resolve a lista de arquivos gerados sem inventar caminhos quando removidos externamente.
 * Prioriza `outputFiles` (com `exists` validado pelo Rust via `is_file()`) e cai para
 * `outputPaths` apenas em DTOs parciais.
 */
export function resolveExportDisplayFiles(item: ExportItemDto): ExportOutputFileDto[] {
  if (Array.isArray(item.outputFiles) && item.outputFiles.length > 0) {
    return item.outputFiles;
  }
  if (Array.isArray(item.outputPaths) && item.outputPaths.length > 0) {
    return item.outputPaths.map((path) => ({ path, exists: true }));
  }
  return [];
}

export function extractFileName(fullPath: string): string {
  const normalized = fullPath.replace(/\\/g, "/");
  const idx = normalized.lastIndexOf("/");
  return idx >= 0 ? normalized.slice(idx + 1) : normalized;
}

export function filterExportsList(
  items: ExportItemDto[],
  filter: ExportsFilterKind,
  searchQuery: string
): ExportItemDto[] {
  const q = searchQuery.trim().toLowerCase();
  return items.filter((item) => {
    const meta = getExportStateMeta(item.state);
    if (filter === "active" && meta.isTerminal) return false;
    if (filter === "ready" && item.state !== "local_ready") return false;
    if (filter === "issues" && item.state !== "failed" && item.state !== "cancelled") {
      return false;
    }
    if (!q) return true;
    return (
      item.gameName.toLowerCase().includes(q) ||
      item.exportId.toLowerCase().includes(q) ||
      item.localPath.toLowerCase().includes(q) ||
      translateExportStatePtBr(item.state).toLowerCase().includes(q)
    );
  });
}

export function formatUtcTimestampPtBr(rawMs: string | undefined): string {
  if (!rawMs) return "—";
  const ms = Number(rawMs);
  if (!Number.isFinite(ms) || ms <= 0) return "—";
  try {
    return new Date(ms).toLocaleString("pt-BR", {
      day: "2-digit",
      month: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
    });
  } catch {
    return "—";
  }
}
