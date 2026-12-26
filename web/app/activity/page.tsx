import { navigate, useSearchParams } from "northstack";
import { AuditLog } from "@/components/kvist/audit-log";
import { EventStream } from "@/components/kvist/events";
import { NoProject } from "@/components/kvist/no-project";
import { Page, PageHeader } from "@/components/kvist/section";
import { Segmented } from "@/components/kvist/segmented";
import { useActiveProject } from "@/components/kvist/use-active-project";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectSeparator,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";

const VIEWS = [
  { value: "events", label: "Branch events" },
  { value: "audit", label: "Audit log" },
] as const;
type View = (typeof VIEWS)[number]["value"];

const ALL = "all";

export default function ActivityPage() {
  const { projects, active } = useActiveProject();
  const params = useSearchParams();
  const view: View = params.get("view") === "audit" ? "audit" : "events";
  // The server has a history of its own even when there is no project.
  const showAll = params.get("scope") === ALL || (view === "audit" && !active);
  const project = showAll ? undefined : active?.project;

  /** The two views have different filters, so none are carried over. */
  function go(next: { view?: View; project?: string }) {
    const target = next.project ?? project?.id ?? ALL;
    const search = new URLSearchParams();
    const projectId = target === ALL ? active?.project.id : target;
    if (projectId) search.set("project", projectId);
    if (target === ALL) search.set("scope", ALL);
    if ((next.view ?? view) === "audit") search.set("view", "audit");
    navigate(`?${search}`, { replace: true });
  }

  const where = project ? project.name : "all projects";
  const picker = (
    <Select value={project?.id ?? ALL} onValueChange={(next) => go({ project: next })}>
      <SelectTrigger size="sm" aria-label="Project" className="max-w-48 min-w-32 text-xs">
        <SelectValue />
      </SelectTrigger>
      <SelectContent position="popper">
        <SelectItem value={ALL}>All projects</SelectItem>
        {projects.length > 0 ? <SelectSeparator /> : null}
        {projects.map((p) => (
          <SelectItem key={p.project.id} value={p.project.id}>
            {p.project.name}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );

  return (
    <Page>
      <title>Activity · Kvist</title>
      <PageHeader
        title="Activity"
        description={
          view === "audit"
            ? `Who changed what in ${where}, newest first.`
            : `What happened to the branches in ${where}, newest first.`
        }
        actions={
          <Segmented
            aria-label="View"
            value={view}
            options={VIEWS}
            onChange={(next) => go({ view: next })}
          />
        }
      />
      {/* Keyed by project, so switching projects starts with every row closed. */}
      {view === "audit" ? (
        <AuditLog key={project?.id ?? ALL} projectId={project?.id} toolbar={picker} />
      ) : active ? (
        <EventStream
          key={project?.id ?? ALL}
          scope={{ projectId: project?.id }}
          toolbar={picker}
        />
      ) : (
        <NoProject>
          Its creates, wakes, snapshots and resets show up here with their latency.
        </NoProject>
      )}
    </Page>
  );
}
