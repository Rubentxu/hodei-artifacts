import { useNotifications } from '@/shared/stores/ui.store';
import { Toast } from '@/components/ui/Toast';

export function NotificationProvider() {
  const { notifications, removeNotification } = useNotifications();

  // Below the 61px header (top-16 plus this padding clears it), so a
  // toast never covers the header or the user zone at any width (HSP-514).
  return (
    <div className="pointer-events-none fixed top-16 right-0 z-50 p-4 space-y-2 w-full max-w-sm">
      {notifications.map(notification => (
        <div key={notification.id} className="pointer-events-auto">
          <Toast
            notification={notification}
            onClose={() => removeNotification(notification.id)}
          />
        </div>
      ))}
    </div>
  );
}
