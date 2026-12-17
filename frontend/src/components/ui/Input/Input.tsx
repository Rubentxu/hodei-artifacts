import type { InputHTMLAttributes } from 'react';
import { forwardRef } from 'react';
import { cn } from '@/shared/utils';

export interface InputProps extends InputHTMLAttributes<HTMLInputElement> {
  variant?: 'default' | 'error';
  inputSize?: 'sm' | 'md' | 'lg';
  leftIcon?: React.ReactNode;
  rightIcon?: React.ReactNode;
  label?: string;
  error?: string;
  helperText?: string;
}

const inputVariants = {
  variant: {
    default:
      'border-[var(--hodei-border)] text-[var(--hodei-text)] focus:border-[var(--hodei-focus-ring)] focus:ring-[var(--hodei-focus-ring)]',
    error:
      'border-[var(--hodei-danger)] text-[var(--hodei-text)] focus:border-[var(--hodei-danger)] focus:ring-[var(--hodei-danger)]',
  },
  inputSize: {
    sm: 'px-3 py-1.5 text-sm',
    md: 'px-3 py-2 text-sm',
    lg: 'px-4 py-3 text-base',
  },
};

const getInputClasses = (
  variant: InputProps['variant'] = 'default',
  inputSize: InputProps['inputSize'] = 'md'
) => {
  return cn(
    'block w-full rounded-md border bg-[var(--hodei-surface)] shadow-sm transition-colors duration-200',
    'focus:outline-none focus:ring-2 focus:ring-offset-0',
    'disabled:bg-[var(--hodei-surface-muted)] disabled:text-[var(--hodei-text-muted)] disabled:cursor-not-allowed',
    'placeholder:text-[var(--hodei-text-faint)]',
    inputVariants.variant[variant],
    inputVariants.inputSize[inputSize]
  );
};

const Input = forwardRef<HTMLInputElement, InputProps>(
  (
    {
      variant = 'default',
      inputSize = 'md',
      leftIcon,
      rightIcon,
      label,
      error,
      helperText,
      className,
      id,
      ...props
    },
    ref
  ) => {
    const inputId = id || `input-${Math.random().toString(36).substr(2, 9)}`;
    const hasError = Boolean(error);
    const currentVariant = hasError ? 'error' : variant;

    return (
      <div className="w-full">
        {label && (
          <label
            htmlFor={inputId}
            className="block text-sm font-medium text-[var(--hodei-text)] mb-1"
          >
            {label}
          </label>
        )}

        <div className="relative">
          {leftIcon && (
            <div className="absolute inset-y-0 left-0 pl-3 flex items-center pointer-events-none">
              <span className="text-[var(--hodei-text-faint)] text-sm">
                {leftIcon}
              </span>
            </div>
          )}

          <input
            ref={ref}
            id={inputId}
            className={cn(
              getInputClasses(currentVariant, inputSize),
              leftIcon && 'pl-10',
              rightIcon && 'pr-10',
              className
            )}
            {...props}
          />

          {rightIcon && (
            <div className="absolute inset-y-0 right-0 pr-3 flex items-center pointer-events-none">
              <span className="text-[var(--hodei-text-faint)] text-sm">
                {rightIcon}
              </span>
            </div>
          )}
        </div>

        {(error || helperText) && (
          <p
            className={cn(
              'mt-1 text-xs',
              error
                ? 'text-[var(--hodei-danger-text)]'
                : 'text-[var(--hodei-text-muted)]'
            )}
          >
            {error || helperText}
          </p>
        )}
      </div>
    );
  }
);

Input.displayName = 'Input';

export default Input;
