import { Card } from '@/components/ui/Card';
import { PageHeader } from '@/components/layout/PageHeader';

const UsersPage = () => {
  return (
    <div>
      <PageHeader
        title="User Management"
        subtitle="Manage system users and their permissions"
      />
      <Card className="p-6">
        <h2 className="text-lg font-semibold mb-4">Users</h2>
        <p className="text-gray-600">
          User management is not available in this deployment.
        </p>
      </Card>
    </div>
  );
};

export default UsersPage;
