package io.local.phonebridge;

import android.content.Context;
import java.util.List;

/** Shell mode has no signed owner approval channel. */
final class ApprovalNotifications {
    ApprovalNotifications(Context context) {}
    boolean enabled() { return false; }
    void update(List<Object> operations) {}
    void update(List<Object> operations, boolean pairingPending) {}
}
