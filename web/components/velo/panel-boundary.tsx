import { useQueryErrorResetBoundary } from "@tanstack/react-query";
import { Component, Suspense, type ReactNode } from "react";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import { cn } from "@/lib/utils";

type BoundaryProps = { children: ReactNode; onReset: () => void; className?: string };

class ErrorCatcher extends Component<BoundaryProps, { error: Error | null }> {
  state = { error: null as Error | null };

  static getDerivedStateFromError(error: unknown) {
    return { error: error instanceof Error ? error : new Error(String(error)) };
  }

  retry = () => {
    this.props.onReset();
    this.setState({ error: null });
  };

  render() {
    const { error } = this.state;
    if (error === null) return this.props.children;
    return (
      <div role="alert" className={cn("flex flex-col items-start gap-3 p-4", this.props.className)}>
        <p className="font-mono text-xs break-words text-destructive">{error.message}</p>
        <Button type="button" variant="outline" size="sm" onClick={this.retry}>
          Try again
        </Button>
      </div>
    );
  }
}

/**
 * Loads and fails on its own, so one slow or broken region never blanks the
 * rest of the page. Give it a `key` to start over when its subject changes.
 */
export function PanelBoundary({
  children,
  fallback,
  className,
}: {
  children: ReactNode;
  fallback: ReactNode;
  className?: string;
}) {
  const { reset } = useQueryErrorResetBoundary();
  return (
    <ErrorCatcher onReset={reset} className={className}>
      <Suspense fallback={fallback}>{children}</Suspense>
    </ErrorCatcher>
  );
}

/** Placeholder rows that only appear if loading takes a moment. */
export function SkeletonRows({ rows = 4, className }: { rows?: number; className?: string }) {
  return (
    <div className={cn("appear-late flex flex-col gap-2 p-4", className)} aria-hidden="true">
      {Array.from({ length: rows }, (_, i) => (
        <Skeleton key={i} className="h-8 w-full" />
      ))}
    </div>
  );
}
