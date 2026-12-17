import type { ButtonHTMLAttributes } from 'react';
import { forwardRef } from 'react';
import { cn } from '@/shared/utils';

export interface ButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: 'primary' | 'secondary' | 'outline' | 'ghost' | 'destructive';
  size?: 'sm' | 'md' | 'lg';
  isLoading?: boolean;
  leftIcon?: React.ReactNode;
  rightIcon?: React.ReactNode;
}

const buttonVariants = {
  variant: {
    primary:
      'bg-[var(--hodei-action)] text-[var(--hodei-action-foreground)] hover:bg-[var(--hodei-action-hover)] focus:ring-[var(--hodei-focus-ring)]',
    secondary:
      'bg-[var(--hodei-surface-muted)] text-[var(--hodei-text)] border border-[var(--hodei-border)] hover:bg-[var(--hodei-border)] focus:ring-[var(--hodei-focus-ring)]',
    outline:
      'border border-[var(--hodei-border)] bg-[var(--hodei-surface)] text-[var(--hodei-text)] hover:bg-[var(--hodei-surface-muted)] focus:ring-[var(--hodei-focus-ring)]',
    ghost:
      'text-[var(--hodei-text)] hover:bg-[var(--hodei-surface-muted)] focus:ring-[var(--hodei-focus-ring)]',
    destructive:
      'bg-red-600 text-white hover:bg-red-700 focus:ring-[var(--hodei-danger)]',
  },
  size: {
    sm: 'px-3 py-1.5 text-sm',
    md: 'px-4 py-2 text-sm',
    lg: 'px-6 py-3 text-base',
  },
};

const getButtonClasses = (
  variant: ButtonProps['variant'] = 'primary',
  size: ButtonProps['size'] = 'md'
) => {
  return cn(
    'inline-flex items-center justify-center gap-2 rounded-md font-medium transition-colors duration-200',
    'focus:outline-none focus:ring-2 focus:ring-offset-2 focus:ring-offset-[var(--hodei-surface)]',
    'disabled:opacity-50 disabled:cursor-not-allowed',
    buttonVariants.variant[variant],
    buttonVariants.size[size]
  );
};

const Button = forwardRef<HTMLButtonElement, ButtonProps>(
  (
    {
      variant = 'primary',
      size = 'md',
      isLoading,
      leftIcon,
      rightIcon,
      className,
      children,
      disabled,
      ...props
    },
    ref
  ) => {
    return (
      <button
        ref={ref}
        className={cn(getButtonClasses(variant, size), className)}
        disabled={isLoading || disabled}
        {...props}
      >
        {isLoading ? (
          <>
            <svg className="animate-spin h-4 w-4" viewBox="0 0 24 24">
              <circle
                className="opacity-25"
                cx="12"
                cy="12"
                r="10"
                stroke="currentColor"
                strokeWidth="4"
                fill="none"
              />
              <path
                className="opacity-75"
                fill="currentColor"
                d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4zm2 5.291A7.962 7.962 0 014 12H0c0 3.042 1.135 5.824 3 7.938l3-2.647z"
              />
            </svg>
            Loading...
          </>
        ) : (
          <>
            {leftIcon && <span className="flex-shrink-0">{leftIcon}</span>}
            {children}
            {rightIcon && <span className="flex-shrink-0">{rightIcon}</span>}
          </>
        )}
      </button>
    );
  }
);

Button.displayName = 'Button';

export default Button;
