package io.local.phonebridge;

import java.util.Arrays;
import java.util.Collections;
import java.util.HashSet;
import java.util.Set;

/**
 * Immutable Layer 1 sensitive-app deny-list (exact mirror of phone-mcp-core::safety).
 * Notifications from these packages are dropped in-process BEFORE parsing or serialization.
 */
public final class HardDenyList {
    private static final Set<String> EXACT_PACKAGES = Collections.unmodifiableSet(new HashSet<String>(Arrays.asList(
            "io.local.phonebridge",
            "io.local.phonecapture",
            "io.local.vdhost",
            "com.chinamworld.bocmbci",
            "com.icbc",
            "com.eg.android.AlipayGphone",
            "com.unionpay",
            "com.ccb.longzhifu",
            "com.chinamworld.main",
            "com.android.bankabc",
            "cmb.pb",
            "com.bankcomm.Bankcomm",
            "com.psbc.mbank",
            "com.ecitic.bank.mobile",
            "com.pingan.paces.ccms",
            "com.cib.cibmb",
            "com.spdbccc.app",
            "com.cebbank.mobile.cemb",
            "com.hxb.mobile",
            "com.cmbc.mobile",
            "com.hexin.plat.android",
            "com.eastmoney.android.berlin",
            "com.xueqiu.android",
            "com.x8bit.bitwarden",
            "com.onepassword.android",
            "keepass2android.keepass2android",
            "com.kunzisoft.keepass.free",
            "com.google.android.apps.authenticator2",
            "com.authy.authy",
            "com.topjohnwu.magisk"
    )));

    private static final String[] BLOCKED_PREFIXES = new String[] {
            "com.ccb.",
            "com.abchina.",
            "com.bankcomm.",
            "com.icbc.",
            "com.boc.",
            "com.cmbchina.",
            "com.pingan.bank",
            "com.huawei.wallet",
            "com.mipay.wallet"
    };

    private HardDenyList() {}

    public static boolean isBlocked(String pkg) {
        if (pkg == null || pkg.isEmpty()) {
            return true;
        }
        if (EXACT_PACKAGES.contains(pkg)) {
            return true;
        }
        for (int i = 0; i < BLOCKED_PREFIXES.length; i++) {
            if (pkg.startsWith(BLOCKED_PREFIXES[i])) {
                return true;
            }
        }
        return false;
    }
}
