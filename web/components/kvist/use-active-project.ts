import { useMemo } from "react";
import { useSuspenseQuery, type QueryClient } from "@tanstack/react-query";
import {
  api,
  call,
  useParams,
  usePathname,
  useSearchParams,
  type ListBranchesOutput,
  type ProjectSummary,
  type RpcClientError,
} from "northstack";
import { inTurn } from "@/lib/in-turn";

const LIST_KEY = ["branches", "list", {}];

let listClient: QueryClient | undefined;
const loadList = inTurn(
  (signal) => call("branches.list", {}, { signal }),
  (list) => listClient?.setQueryData<ListBranchesOutput>(LIST_KEY, list),
);

/**
 * Not `api.branches.list.useQuery`: that starts over on every change to any branch,
 * so a long list would stand still for as long as someone keeps creating branches.
 */
export function useBranchList(): ListBranchesOutput {
  return useSuspenseQuery<ListBranchesOutput, RpcClientError>({
    queryKey: LIST_KEY,
    queryFn: ({ client }) => {
      listClient = client;
      return loadList();
    },
  }).data;
}

/** Every branch on the engine. One shared query: the sidebar and tree filter it locally. */
export function useAllBranches() {
  return useBranchList().branches;
}

/** One project's branches. The same array until something in the list changes. */
export function useProjectBranches(projectId: string | undefined) {
  const branches = useAllBranches();
  return useMemo(
    () => branches.filter((b) => b.branch.projectId === projectId),
    [branches, projectId],
  );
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
