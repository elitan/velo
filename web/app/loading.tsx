import { Skeleton } from "@/components/ui/skeleton";
import { Page } from "@/components/velo/section";

export default function LoadingPage() {
  return (
    <Page>
      <div role="status" className="appear-late flex flex-col gap-6">
        <span className="sr-only">Loading</span>
        <Skeleton className="h-7 w-48" />
        <Skeleton className="h-20 w-full" />
        <Skeleton className="h-64 w-full" />
      </div>
    </Page>
  );
}
