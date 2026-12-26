import { useMemo, useState } from "react";
import {
  ActivityIcon,
  ArchiveRestoreIcon,
  CheckIcon,
  ChevronsUpDownIcon,
  ExternalLinkIcon,
  GaugeIcon,
  GitBranchIcon,
  LogOutIcon,
  PlusIcon,
  SlidersHorizontalIcon,
  WrenchIcon,
  type LucideIcon,
} from "lucide-react";
import { api, navigate, refresh, usePathname, type RealtimeStatus } from "northstack";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { plural } from "@/lib/format";
import { flattenTree, type TreeNode } from "@/lib/tree";
import { cn } from "@/lib/utils";
import { KvistMark } from "./brand";
import { CommandButton } from "./command-palette";
import { useOpenDialog } from "./dialogs";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { StatusDot } from "./status";
import {
  projectHref,
  useActiveProject,
  useBranchListReconnect,
  useProjectBranches,
} from "./use-active-project";
import { useLive } from "./use-live";
import { useRowWindow } from "./use-row-window";

export function Sidebar() {
  return (
    <div className="flex h-full min-h-0 flex-col bg-sidebar">
      <a
        href="/"
        className="flex h-14 shrink-0 items-center gap-2 px-4 font-semibold tracking-tight"
      >
        <KvistMark className="size-5" />
        Kvist
      </a>
      <PanelBoundary fallback={<SkeletonRows rows={5} className="flex-1" />} className="flex-1">
        <SidebarBody />
      </PanelBoundary>
      <div className="flex shrink-0 flex-col gap-0.5 border-t px-3 py-2">
        <a href="/_admin" target="_blank" rel="noreferrer" className={navItemClass(false)}>
          <WrenchIcon className="size-4" />
          Ops console
          <ExternalLinkIcon className="ml-auto size-3 opacity-60" />
        </a>
        <LiveIndicator />
        <PanelBoundary fallback={null} className="p-0">
          <SidebarSignOut />
        </PanelBoundary>
      </div>
    </div>
  );
}

function SidebarSignOut() {
  const status = api.system.authStatus.useQuery(null);
  const logout = api.auth.logout.useMutation({
    onSuccess: async () => {
      await refresh();
      navigate("/login");
    },
  });

  if (!status.authRequired || !status.signedIn) {
    return null;
  }

  return (
    <button
      type="button"
      onClick={() => logout.mutate(null)}
      disabled={logout.isPending}
      className={cn(navItemClass(false), "mt-0.5 w-full cursor-pointer text-left")}
      title={status.userEmail ?? undefined}
    >
      <LogOutIcon className="size-4 shrink-0" />
      <span className="truncate">{status.userEmail ?? "Sign out"}</span>
    </button>
  );
}

function SidebarBody() {
  const { active } = useActiveProject();
  const projectId = active?.project.id;
  return (
    <>
      <div className="flex flex-col gap-2 px-3">
        <ProjectSwitcher />
        <CommandButton />
      </div>
      <nav aria-label="Main" className="mt-4 flex flex-col gap-0.5 px-3">
        <NavLink path="/" projectId={projectId} icon={GitBranchIcon} label="Branches" />
        <NavLink path="/activity" projectId={projectId} icon={ActivityIcon} label="Activity" />
        <NavLink
          path="/backups"
          projectId={projectId}
          icon={ArchiveRestoreIcon}
          label="Backups & PITR"
        />
        <NavLink path="/benchmark" projectId={projectId} icon={GaugeIcon} label="Benchmark Lab" />
        <NavLink
          path="/settings"
          projectId={projectId}
          icon={SlidersHorizontalIcon}
          label="API & Settings"
        />
      </nav>
      <BranchJumpList projectId={projectId} />
    </>
  );
}

function navItemClass(isCurrent: boolean): string {
  return cn(
    "flex h-8 items-center gap-2.5 rounded-md px-2 text-sm max-lg:h-10 text-muted-foreground transition-colors outline-none hover:bg-accent/60 hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50",
    isCurrent && "bg-accent font-medium text-foreground",
  );
}

function NavLink({
  path,
  projectId,
  icon: Icon,
  label,
}: {
  path: string;
  projectId: string | undefined;
  icon: LucideIcon;
  label: string;
}) {
  const isCurrent = usePathname() === path;
  return (
    <a
      href={projectHref(path, projectId)}
      aria-current={isCurrent ? "page" : undefined}
      className={navItemClass(isCurrent)}
    >
      <Icon className="size-4" />
      {label}
    </a>
  );
}

function ProjectSwitcher() {
  const { projects, active } = useActiveProject();
  const openDialog = useOpenDialog();
  const pathname = usePathname();
  // A branch page belongs to one project, so switching goes to that project's tree.
  const target = pathname.startsWith("/branches/") ? "/" : pathname;

  return (
    <DropdownMenu modal={false}>
      <DropdownMenuTrigger asChild>
        <Button variant="outline" className="h-11 w-full justify-between px-3">
          <span className="flex min-w-0 flex-col items-start leading-tight">
            <span className="max-w-full truncate text-sm">{active?.project.name ?? "No project"}</span>
            {active ? (
              <span className="text-xs font-normal text-muted-foreground tabular-nums">
                {plural(active.branchCount, "branch", "branches")}
              </span>
            ) : null}
          </span>
          <ChevronsUpDownIcon className="text-muted-foreground" />
          <span className="sr-only">Switch project</span>
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="w-(--radix-dropdown-menu-trigger-width)">
        <DropdownMenuLabel className="text-xs font-normal text-muted-foreground">
          Projects
        </DropdownMenuLabel>
        {projects.map(({ project, branchCount }) => (
          <DropdownMenuItem key={project.id} asChild>
            <a href={projectHref(target, project.id)}>
              <span className="truncate">{project.name}</span>
              <span className="ml-auto text-xs text-muted-foreground tabular-nums">
                {branchCount}
              </span>
              <CheckIcon className={cn(project.id !== active?.project.id && "invisible")} />
            </a>
          </DropdownMenuItem>
        ))}
        <DropdownMenuSeparator />
        <DropdownMenuItem onSelect={() => openDialog({ kind: "new-project" })}>
          <PlusIcon />
          New project
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

function BranchJumpList({ projectId }: { projectId: string | undefined }) {
  const branches = useProjectBranches(projectId);
  const rows = useMemo(() => flattenTree(branches), [branches]);
  if (rows.length === 0) return <div className="flex-1" />;
  return (
    <nav aria-label="Jump to branch" className="mt-6 flex min-h-0 flex-1 flex-col">
      <p className="px-5 pb-1.5 text-xs text-muted-foreground">Jump to branch</p>
      <JumpRows rows={rows} />
    </nav>
  );
}

function JumpRows({ rows }: { rows: TreeNode[] }) {
  const pathname = usePathname();
  const [focusedId, setFocusedId] = useState<string>();
  const current = rows.findIndex(({ view }) => pathname === `/branches/${view.branch.id}`);
  const focused = rows.findIndex(({ view }) => view.branch.id === focusedId);
  const { ref, pieces, rowHeight, isPartial } = useRowWindow<HTMLUListElement>({
    count: rows.length,
    estimate: 30,
    keep: focused === -1 ? [current] : [current, focused - 1, focused, focused + 1],
  });
  return (
    <ul ref={ref} className="flex min-h-0 flex-1 flex-col overflow-y-auto px-3 pb-2.5">
      {pieces.map((piece) => {
        if ("rows" in piece) {
          return (
            <li
              key={`gap-${piece.before}`}
              aria-hidden="true"
              className="shrink-0"
              style={{ height: piece.rows * rowHeight }}
            />
          );
        }
        const node = rows[piece.row];
        if (!node) return null;
        const { branch } = node.view;
        const isCurrent = piece.row === current;
        return (
          <li
            key={branch.id}
            aria-setsize={isPartial ? rows.length : undefined}
            aria-posinset={isPartial ? piece.row + 1 : undefined}
            onFocus={() => setFocusedId(branch.id)}
            className="shrink-0 pb-0.5"
          >
            <a
              href={`/branches/${branch.id}`}
              aria-current={isCurrent ? "page" : undefined}
              title={branch.name}
              className={cn(navItemClass(isCurrent), "h-7 max-lg:h-9")}
              // Shows the tree's shape, but stops before deep names run out of room.
              style={{ paddingLeft: 8 + Math.min(node.depth, 4) * 12 }}
            >
              <span className="flex w-4 shrink-0 justify-center">
                <StatusDot status={branch.status} />
              </span>
              <span className="truncate">{branch.name}</span>
            </a>
          </li>
        );
      })}
    </ul>
  );
}

const REALTIME: Record<RealtimeStatus, { label: string; dot: string }> = {
  open: { label: "Live updates", dot: "bg-live" },
  connecting: { label: "Connecting…", dot: "bg-warn animate-pulse" },
  reconnecting: { label: "Reconnecting…", dot: "bg-warn animate-pulse" },
  idle: { label: "Updates paused", dot: "bg-idle" },
};

/** Whether changes made by others show up by themselves. */
function LiveIndicator() {
  const status = useLive();
  useBranchListReconnect(status);
  const { label, dot } = REALTIME[status];
  return (
    <div
      role="status"
      className="flex h-7 items-center gap-2.5 px-2 text-xs text-muted-foreground"
    >
      <span aria-hidden="true" className="flex w-4 justify-center">
        <span className={cn("size-1.5 rounded-full", dot)} />
      </span>
      {label}
    </div>
  );
}
