import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import {
  ActivityIcon,
  ArchiveIcon,
  ArchiveRestoreIcon,
  BoxIcon,
  GaugeIcon,
  GitBranchIcon,
  GitBranchPlusIcon,
  PlusIcon,
  SearchIcon,
  SlidersHorizontalIcon,
  type LucideIcon,
} from "lucide-react";
import { navigate, usePathname, type BranchListItem } from "northstack";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { formatCount, plural } from "@/lib/format";
import { IS_MAC } from "@/lib/platform";
import { useOpenDialog, type DialogRequest } from "./dialogs";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { matches, SearchList, type SearchGroup, type SearchItem } from "./search-list";
import { StatusDot, statusLabel } from "./status";
import { projectHref, useActiveProject, useAllBranches } from "./use-active-project";

const OpenPaletteContext = createContext<() => void>(() => {});

/** The shortcut that opens the palette. On a Mac, Ctrl+K deletes to the end of a line in text fields. */
function isShortcut(event: KeyboardEvent): boolean {
  if (event.key.toLowerCase() !== "k" || event.shiftKey || event.altKey) return false;
  if (event.metaKey) return true;
  const isTyping =
    event.target instanceof HTMLElement &&
    event.target.closest("input, textarea, [contenteditable]") !== null;
  return event.ctrlKey && !(IS_MAC && isTyping);
}

/** Another open dialog may hold unsaved input or a one-time password. */
function isBusyWithDialog(): boolean {
  return (
    document.querySelector("[data-slot=dialog-content], [data-slot=alert-dialog-content]") !== null
  );
}

export function CommandPaletteProvider({ children }: { children: ReactNode }) {
  const [open, setOpen] = useState(false);
  const openPalette = useCallback(() => setOpen(true), []);

  useEffect(
    function listenForShortcut() {
      function onKeyDown(event: KeyboardEvent) {
        if (!isShortcut(event)) return;
        event.preventDefault();
        if (open) setOpen(false);
        else if (!isBusyWithDialog()) setOpen(true);
      }
      window.addEventListener("keydown", onKeyDown);
      return () => window.removeEventListener("keydown", onKeyDown);
    },
    [open],
  );

  return (
    <OpenPaletteContext.Provider value={openPalette}>
      {children}
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent
          showCloseButton={false}
          className="top-[12dvh] translate-y-0 gap-0 overflow-hidden bg-popover p-0 sm:max-w-xl"
        >
          <DialogTitle className="sr-only">Command bar</DialogTitle>
          <DialogDescription className="sr-only">
            Search branches, projects, pages and actions. Use the arrow keys and Enter.
          </DialogDescription>
          <PanelBoundary fallback={<SkeletonRows rows={5} />}>
            <Commands onDone={() => setOpen(false)} />
          </PanelBoundary>
        </DialogContent>
      </Dialog>
    </OpenPaletteContext.Provider>
  );
}

/** Sits in the sidebar and teaches the shortcut. */
export function CommandButton() {
  const openPalette = useContext(OpenPaletteContext);
  return (
    <button
      type="button"
      onClick={openPalette}
      aria-keyshortcuts={IS_MAC ? "Meta+K" : "Control+K"}
      className="flex h-8 w-full items-center gap-2.5 rounded-md border bg-background/40 px-2 text-sm text-muted-foreground transition-colors outline-none hover:bg-accent/60 hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50"
    >
      <SearchIcon className="size-4" />
      Search
      <Kbd className="ml-auto">{IS_MAC ? "⌘K" : "Ctrl K"}</Kbd>
    </button>
  );
}

/** The same search for the mobile bar, where there is no shortcut to teach. */
export function CommandIconButton({ className }: { className?: string }) {
  const openPalette = useContext(OpenPaletteContext);
  return (
    <Button
      variant="ghost"
      size="icon"
      aria-label="Search"
      onClick={openPalette}
      className={className}
    >
      <SearchIcon />
    </Button>
  );
}

function Kbd({ children, className = "" }: { children: ReactNode; className?: string }) {
  return (
    <kbd
      className={`inline-flex h-5 min-w-5 items-center justify-center rounded-sm border bg-muted/60 px-1 font-sans text-[0.6875rem] text-muted-foreground ${className}`}
    >
      {children}
    </kbd>
  );
}

/** Before you type, a long branch list would push everything else out of view. */
const UNFILTERED_BRANCHES = 7;
/** Nobody reads further than this. Typing one more letter is quicker. */
const MAX_BRANCHES = 50;

type Command = {
  id: string;
  icon: LucideIcon;
  label: string;
  /** Other words people may type for it. */
  keywords: string;
  detail?: string;
  run: () => void;
};

function Commands({ onDone }: { onDone: () => void }) {
  const { projects, active } = useActiveProject();
  const branches = useAllBranches();
  const openDialog = useOpenDialog();
  const pathname = usePathname();
  const projectId = active?.project.id;

  // This project's branches first, most recently used on top.
  const sorted = useMemo(
    () =>
      branches
        .map(({ branch }) => ({
          id: branch.id,
          isHere: Number(branch.projectId === projectId),
          usedAt: Date.parse(branch.lastActiveAt),
        }))
        .sort((a, b) => b.isHere - a.isHere || b.usedAt - a.usedAt)
        .map(({ id }) => id),
    // The order holds still while the palette is open.
    [],
  );
  const byId = useMemo(() => new Map(branches.map((view) => [view.branch.id, view])), [branches]);

  const go = (href: string) => () => navigate(href);
  const dialog = (request: DialogRequest) => () => openDialog(request);
  const page = (id: string, icon: LucideIcon, label: string, keywords: string): Command => ({
    id,
    icon,
    label,
    keywords,
    run: go(projectHref(id, projectId)),
  });

  const pages = [
    page("/", GitBranchIcon, "Overview", "branches tree home"),
    page("/activity", ActivityIcon, "Activity", "events history log timeline"),
    page("/backups", ArchiveRestoreIcon, "Backups & PITR", "restore recover point in time vault"),
    page("/benchmark", GaugeIcon, "Benchmark Lab", "speed latency performance"),
    page("/settings", SlidersHorizontalIcon, "API & Settings", "keys rest engine config"),
  ];

  const actions: Command[] = [
    ...(projectId
      ? [
          {
            id: "new-branch",
            icon: GitBranchPlusIcon,
            label: "New branch",
            keywords: "create fork clone",
            run: dialog({ kind: "create-branch", projectId }),
          },
          {
            id: "take-backup",
            icon: ArchiveIcon,
            label: "Take backup",
            keywords: "create back up now vault",
            run: dialog({ kind: "create-backup", projectId }),
          },
        ]
      : []),
    {
      id: "new-project",
      icon: PlusIcon,
      label: "New project",
      keywords: "create cluster",
      run: dialog({ kind: "new-project" }),
    },
  ];

  const switches: Command[] = projects
    .filter(({ project }) => project.id !== projectId)
    .map(({ project, branchCount }) => ({
      id: `project-${project.id}`,
      icon: BoxIcon,
      label: project.name,
      keywords: `${project.slug} switch project`,
      detail: plural(branchCount, "branch", "branches"),
      // A branch page belongs to one project, so switching goes to that project's tree.
      run: go(projectHref(pathname.startsWith("/branches/") ? "/" : pathname, project.id)),
    }));

  function select(run: () => void) {
    return function runAndClose() {
      onDone();
      run();
    };
  }

  function commandItem({ id, icon: Icon, label, detail, run }: Command): SearchItem {
    return {
      id,
      onSelect: select(run),
      content: (
        <>
          <Icon aria-hidden="true" className="text-muted-foreground" />
          <span className="truncate">{label}</span>
          {detail ? (
            <span className="ml-auto text-xs text-muted-foreground tabular-nums">{detail}</span>
          ) : null}
        </>
      ),
    };
  }

  function branchItem({ branch, projectSlug }: BranchListItem): SearchItem {
    return {
      id: branch.id,
      onSelect: select(go(`/branches/${branch.id}`)),
      content: (
        <>
          <span className="flex w-4 shrink-0 justify-center">
            <StatusDot status={branch.status} />
          </span>
          <span className="truncate">{branch.name}</span>
          {branch.projectId === projectId ? null : (
            <span className="shrink-0 text-xs text-muted-foreground">in {projectSlug}</span>
          )}
          <span className="ml-auto text-xs text-muted-foreground">
            {statusLabel(branch.status)}
          </span>
        </>
      ),
    };
  }

  function groupsFor(query: string): SearchGroup[] {
    // Live state comes from `branches`, the held order from `sorted`.
    const found = sorted.flatMap((id) => {
      const view = byId.get(id);
      if (!view) return [];
      const { name, slug, status } = view.branch;
      const text = [name, slug, view.projectSlug, statusLabel(status), "branch"];
      return matches(query, ...text) ? [view] : [];
    });
    const hits = (commands: Command[]) =>
      commands.filter((c) => matches(query, c.label, c.keywords)).map(commandItem);
    return [
      {
        heading:
          query && found.length > MAX_BRANCHES
            ? `Branches, first ${MAX_BRANCHES} of ${formatCount(found.length)}`
            : "Branches",
        items: found.slice(0, query ? MAX_BRANCHES : UNFILTERED_BRANCHES).map(branchItem),
      },
      { heading: "Actions", items: hits(actions) },
      { heading: "Go to", items: hits(pages) },
      { heading: "Switch project", items: hits(switches) },
    ];
  }

  return (
    <SearchList
      label="Command bar"
      placeholder="Jump to a branch, page or action"
      groupsFor={groupsFor}
      empty={(query) => `Nothing matches "${query}".`}
      className="max-h-[min(28rem,70dvh)]"
      footer={
        <p className="hidden shrink-0 items-center gap-1.5 border-t px-3 py-2 text-xs text-muted-foreground sm:flex">
          <Kbd>↑</Kbd>
          <Kbd>↓</Kbd> to move
          <Kbd className="ml-3">↵</Kbd> to open
          <Kbd className="ml-3">esc</Kbd> to close
        </p>
      }
    />
  );
}
