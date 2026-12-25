import { EventStream } from "@/components/kvist/events";
import { NoProject } from "@/components/kvist/no-project";
import { Page, PageHeader } from "@/components/kvist/section";
import { useActiveProject } from "@/components/kvist/use-active-project";

export default function ActivityPage() {
  const { active } = useActiveProject();
  const project = active?.project;

  return (
    <Page>
      <title>Activity · Kvist</title>
      <PageHeader
        title="Activity"
        description={
          project ? `What happened to the branches in ${project.name}, newest first.` : undefined
        }
      />
      {/* Keyed by project, so switching projects starts with clear filters. */}
      {project ? (
        <EventStream key={project.id} scope={{ projectId: project.id }} />
      ) : (
        <NoProject>Its creates, wakes, snapshots and merges show up here with their latency.</NoProject>
      )}
    </Page>
  );
}
