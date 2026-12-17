import React from 'react';
import { cn } from '@/shared/utils';
import { Spinner } from '@/components/ui/Spinner';

export interface Column<T> {
  key: keyof T | 'actions';
  title: string;
  sortable?: boolean;
  render?: (value: any, row: T) => React.ReactNode;
  className?: string;
}

export interface DataTableProps<T> {
  data: T[];
  columns: Column<T>[];
  loading?: boolean;
  className?: string;
  onSort?: (field: keyof T, direction: 'asc' | 'desc') => void;
  sortField?: keyof T;
  sortDirection?: 'asc' | 'desc';
}

export function DataTable<T extends Record<string, any>>({
  data,
  columns,
  loading = false,
  className,
  onSort,
  sortField,
  sortDirection,
}: DataTableProps<T>) {
  const handleSort = (column: Column<T>) => {
    if (!column.sortable || !onSort || column.key === 'actions') return;

    const newDirection =
      sortField === column.key && sortDirection === 'asc' ? 'desc' : 'asc';
    onSort(column.key as keyof T, newDirection);
  };

  const getSortIcon = (column: Column<T>) => {
    if (!column.sortable || column.key === 'actions') return null;

    if (sortField !== column.key) {
      return <span className="text-[var(--hodei-text-faint)]">↕️</span>;
    }

    return sortDirection === 'asc' ? (
      <span className="text-[var(--hodei-link)]">↑</span>
    ) : (
      <span className="text-[var(--hodei-link)]">↓</span>
    );
  };

  if (loading) {
    return (
      <div className="flex items-center justify-center p-8">
        <Spinner size="lg" />
        <span className="ml-2 text-[var(--hodei-text-muted)]">Loading...</span>
      </div>
    );
  }

  if (!data || data.length === 0) {
    return (
      <div className="text-center py-8 text-[var(--hodei-text-muted)]">
        No data available
      </div>
    );
  }

  return (
    <div className={cn('overflow-x-auto', className)}>
      <table className="min-w-full divide-y divide-[var(--hodei-border)]">
        <thead className="bg-[var(--hodei-surface-muted)]">
          <tr>
            {columns.map(column => (
              <th
                key={String(column.key)}
                className={cn(
                  'px-6 py-3 text-left text-xs font-medium text-[var(--hodei-text-muted)] uppercase tracking-wider',
                  column.sortable &&
                    column.key !== 'actions' &&
                    'cursor-pointer hover:bg-[var(--hodei-surface)]',
                  column.className
                )}
                onClick={() => handleSort(column)}
              >
                <div className="flex items-center space-x-1">
                  <span>{column.title}</span>
                  {getSortIcon(column)}
                </div>
              </th>
            ))}
          </tr>
        </thead>
        <tbody className="bg-[var(--hodei-surface)] divide-y divide-[var(--hodei-border)]">
          {data.map((row, index) => (
            <tr
              key={index}
              className="hover:bg-[var(--hodei-surface-muted)] transition-colors"
            >
              {columns.map(column => (
                <td
                  key={String(column.key)}
                  className="px-6 py-4 whitespace-nowrap text-sm text-[var(--hodei-text)]"
                >
                  {column.render
                    ? column.render(
                        column.key === 'actions' ? undefined : row[column.key],
                        row
                      )
                    : String(row[column.key] || '')}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

export default DataTable;
