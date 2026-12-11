import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import PoliciesPage from './PoliciesPage';
import { iamPolicyService } from '@/features/policies/services/policyApi';

vi.mock('@/features/policies/services/policyApi', () => ({
  iamPolicyService: {
    list: vi.fn(),
    get: vi.fn(),
    create: vi.fn(),
    update: vi.fn(),
    delete: vi.fn(),
  },
}));

beforeEach(() => {
  vi.resetAllMocks();
  vi.mocked(iamPolicyService.list).mockResolvedValue([]);
});
describe('IAM policy route', () => {
  it('confirms creation only after the backend answers', async () => {
    let resolve!: (value: {
      hrn: string;
      content: string;
      description: null;
    }) => void;
    vi.mocked(iamPolicyService.create).mockReturnValue(
      new Promise(r => {
        resolve = r;
      })
    );
    render(<PoliciesPage />);
    fireEvent.change(screen.getByLabelText('Policy ID'), {
      target: { value: 'sample' },
    });
    fireEvent.change(screen.getByLabelText('Cedar content'), {
      target: { value: 'permit(principal, action, resource);' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    expect(iamPolicyService.create).toHaveBeenCalledWith(
      'sample',
      'permit(principal, action, resource);',
      '',
      []
    );
    expect(screen.queryByRole('status')).toBeNull();
    resolve({ hrn: 'policy-hrn', content: '', description: null });
    expect(await screen.findByRole('status')).toHaveTextContent(
      'IAM policy created'
    );
  });
  it('shows refusal without a success message', async () => {
    vi.mocked(iamPolicyService.create).mockRejectedValue({
      status: 403,
      message: 'Permission denied',
    });
    render(<PoliciesPage />);
    fireEvent.change(screen.getByLabelText('Policy ID'), {
      target: { value: 'sample' },
    });
    fireEvent.change(screen.getByLabelText('Cedar content'), {
      target: { value: 'permit;' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    await waitFor(() =>
      expect(screen.getByRole('alert')).toHaveTextContent('Permission denied')
    );
    expect(screen.queryByRole('status')).toBeNull();
  });
});
