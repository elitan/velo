import { EventStream } from "@/components/velo/events";
import { Page, PageHeader } from "@/components/velo/section";
import { useActiveProject } from "@/components/velo/use-active-project";

export default function ActivityPage() {
  const { active } = useActiveProject();
  const project = active?.project;

  return (
    <Page>
      <title>Activity · Velo</title>
      <PageHeader
        title="Activity"
        description={
          project
            ? `What happened to the branches in ${project.name}, newest first.`
            : "Create a project first. Its history shows up here."
        }
      />
      {/* Keyed by project, so switching projects starts with clear filters. */}
      {project ? <EventStream key={project.id} scope={{ projectId: project.id }} /> : null}
    </Page>
  );
}
