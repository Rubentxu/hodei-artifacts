import React from 'react';
import { cn } from '@/shared/utils';

function Skeleton({
  className,
  ...props
}: React.HTMLAttributes<HTMLDivElement>) {
  return (
    <div
      className={cn(
        'animate-pulse rounded-md bg-[var(--hodei-surface-muted)]',
        className
      )}
      {...props}
    />
  );
}

export default Skeleton;
