import { api, useParams, usePathname, useSearchParams, type ProjectSummary } from "northstack";

/** Every branch on the engine. One shared query: the sidebar and tree filter it locally. */
export function useAllBranches() {
  return api.branches.list.useQuery({}).branches;
}

/**
 * The project in view. The URL decides: the open branch's project first, then
 * `?project=`, then the first project.
 */
export function useActiveProject(): {
  projects: ProjectSummary[];
  active: ProjectSummary | undefined;
} {
  const { projects } = api.projects.list.useQuery(null);
  const branches = useAllBranches();
  const pathname = usePathname();
  const { id } = useParams<{ id: string }>();
  const requested = useSearchParams().get("project");

  const openBranch = pathname.startsWith("/branches/")
    ? branches.find((b) => b.branch.id === id)
    : undefined;
  const wanted = openBranch?.branch.projectId ?? requested;
  return { projects, active: projects.find((p) => p.project.id === wanted) ?? projects[0] };
}

/** Link to a top-level page that keeps the current project. */
export function projectHref(path: string, projectId: string | undefined): string {
  return projectId ? `${path}?project=${projectId}` : path;
}
