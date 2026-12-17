import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent } from '@shared/test/test-utils';
import Button from '../Button';

describe('Button', () => {
  it('renders with default props', () => {
    render(<Button>Click me</Button>);

    const button = screen.getByRole('button', { name: /click me/i });
    expect(button).toBeInTheDocument();
    expect(button).toBeEnabled();
  });

  it('renders with different variants', () => {
    const { rerender } = render(<Button variant="primary">Primary</Button>);
    expect(screen.getByRole('button')).toBeInTheDocument();

    rerender(<Button variant="secondary">Secondary</Button>);
    expect(screen.getByRole('button')).toBeInTheDocument();

    rerender(<Button variant="outline">Outline</Button>);
    expect(screen.getByRole('button')).toBeInTheDocument();

    rerender(<Button variant="destructive">Destructive</Button>);
    expect(screen.getByRole('button')).toBeInTheDocument();
  });

  it('renders with different sizes', () => {
    const { rerender } = render(<Button size="sm">Small</Button>);
    expect(screen.getByRole('button')).toBeInTheDocument();

    rerender(<Button size="lg">Large</Button>);
    expect(screen.getByRole('button')).toBeInTheDocument();

    rerender(<Button size="md">Medium</Button>);
    expect(screen.getByRole('button')).toBeInTheDocument();
  });

  it('handles click events', () => {
    const handleClick = vi.fn();
    render(<Button onClick={handleClick}>Click me</Button>);

    const button = screen.getByRole('button', { name: /click me/i });
    fireEvent.click(button);

    expect(handleClick).toHaveBeenCalledTimes(1);
  });

  it('is disabled when disabled prop is true', () => {
    render(<Button disabled>Disabled</Button>);

    const button = screen.getByRole('button', { name: /disabled/i });
    expect(button).toBeDisabled();
  });

  it('shows loading state', () => {
    render(<Button isLoading>Loading</Button>);

    const button = screen.getByRole('button', { name: /loading/i });
    expect(button).toBeDisabled();
  });

  it('applies custom className', () => {
    render(<Button className="custom-class">Custom</Button>);

    const button = screen.getByRole('button', { name: /custom/i });
    expect(button).toHaveClass('custom-class');
  });

  it('uses the action token for the primary variant', () => {
    render(<Button variant="primary">Primary</Button>);

    const button = screen.getByRole('button', { name: /primary/i });
    expect(button.className).toContain('bg-[var(--hodei-action)]');
    expect(button.className).toContain('text-[var(--hodei-action-foreground)]');
    expect(button.className).toContain('hover:bg-[var(--hodei-action-hover)]');
    expect(button.className).toContain('focus:ring-[var(--hodei-focus-ring)]');
    expect(button.className).not.toContain('bg-blue-600');
    expect(button.className).not.toContain('hover:bg-blue-700');
  });

  it('keeps the action token and the disabled state when disabled', () => {
    render(
      <Button variant="primary" disabled>
        Disabled primary
      </Button>
    );

    const button = screen.getByRole('button', { name: /disabled primary/i });
    expect(button).toBeDisabled();
    expect(button.className).toContain('bg-[var(--hodei-action)]');
    expect(button.className).toContain('disabled:opacity-50');
    expect(button.className).toContain('disabled:cursor-not-allowed');
  });

  it('renders its children inside the button', () => {
    render(<Button>Save</Button>);

    const button = screen.getByRole('button', { name: /save/i });
    expect(button).toHaveTextContent('Save');
  });
});
