import { createContext, useContext, useEffect, useState, type ReactNode } from "react";
import type { SemanticAccess } from "../../../../packages/contracts/generated/boundary.ts";
import { api } from "./api.ts";

const roles = {
  user: { label: "普通用户", description: "可查阅数据字典并提出语义纠错建议。" },
  maintainer: {
    label: "语义维护者",
    description: "可维护自己负责的表、指标或文档等语义。",
  },
  super_maintainer: {
    label: "超级维护者",
    description: "可维护本空间全部共享语义。",
  },
} satisfies Record<
  SemanticAccess["highest_role"],
  { label: string; description: string }
>;

type RoleState = {
  role: SemanticAccess["highest_role"] | null;
  failed: boolean;
  canManageModels: boolean | null;
};

const RoleContext = createContext<RoleState | null>(null);

export function useWorkspaceRoleState(user: string): RoleState {
  const [state, setState] = useState<{
    user: string;
    role: SemanticAccess["highest_role"] | null;
    failed: boolean;
    canManageModels: boolean | null;
  }>({
    user,
    role: null,
    failed: false,
    canManageModels: null,
  });
  useEffect(() => {
    if (!user) {
      setState({ user: "", role: null, failed: false, canManageModels: null });
      return;
    }
    let active = true;
    let roleRequest = 0;
    let modelAccessRequest = 0;
    setState({ user, role: null, failed: false, canManageModels: null });
    const refreshRole = async () => {
      if (document.hidden) return;
      const current = ++roleRequest;
      try {
        const access = await api("SemanticAccess", "/semantic-access");
        if (active && current === roleRequest) {
          setState(previous => previous.user === user
            ? { ...previous, role: access.highest_role, failed: false }
            : { user, role: access.highest_role, failed: false, canManageModels: null });
        }
      } catch {
        if (active && current === roleRequest) {
          setState(previous => previous.user === user
            ? { ...previous, role: null, failed: true }
            : { user, role: null, failed: true, canManageModels: null });
        }
      }
    };
    const refreshModelAccess = async () => {
      if (document.hidden) return;
      const current = ++modelAccessRequest;
      try {
        const access = await api("ModelConfigurationAccess", "/model-configuration/access");
        if (active && current === modelAccessRequest) {
          setState(previous => previous.user === user
            ? { ...previous, canManageModels: access.can_manage_models }
            : { user, role: null, failed: false, canManageModels: access.can_manage_models });
        }
      } catch {
        if (active && current === modelAccessRequest) {
          setState(previous => previous.user === user
            ? { ...previous, canManageModels: null }
            : { user, role: null, failed: false, canManageModels: null });
        }
      }
    };
    // 角色与模型配置入口权限并发刷新且互不阻塞；进入、回到页面或收到权限信号时核对，不做定时轮询。
    const refresh = () => {
      void refreshRole();
      void refreshModelAccess();
    };
    refresh();
    window.addEventListener("focus", refresh);
    document.addEventListener("visibilitychange", refresh);
    window.addEventListener("workspace-role-refresh", refresh);
    return () => {
      active = false;
      window.removeEventListener("focus", refresh);
      document.removeEventListener("visibilitychange", refresh);
      window.removeEventListener("workspace-role-refresh", refresh);
    };
  }, [user]);
  return state.user === user
    ? { role: state.role, failed: state.failed, canManageModels: state.canManageModels }
    : { role: null, failed: false, canManageModels: null };
}

export function useProvidedWorkspaceRole(user: string): RoleState {
  const provided = useContext(RoleContext);
  const fallback = useWorkspaceRoleState(provided ? "" : user);
  return provided ?? fallback;
}

export function WorkspaceRoleProvider({ value, children }: { value: RoleState; children: ReactNode }) {
  return <RoleContext.Provider value={value}>{children}</RoleContext.Provider>;
}

export function WorkspaceRole({ user = "" }: { user?: string }) {
  const provided = useContext(RoleContext);
  const fallback = useWorkspaceRoleState(provided ? "" : user);
  const { role, failed } = provided ?? fallback;
  const detail = role ? roles[role] : null;
  return (
    <span
      className="identity-role"
      role="status"
      aria-label="当前空间最高角色"
      title={
        detail
          ? detail.description + " 数据查询与执行权限由 Datasight 单独校验。"
          : undefined
      }
    >
      {detail?.label ?? (failed ? "角色暂不可用" : "角色加载中…")}
    </span>
  );
}
