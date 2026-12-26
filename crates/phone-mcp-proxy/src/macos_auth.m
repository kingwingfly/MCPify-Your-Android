#import <Foundation/Foundation.h>
#import <LocalAuthentication/LocalAuthentication.h>
#include <stddef.h>
#include <string.h>

static void copy_err_msg(char *err_buf, size_t err_buf_len, const char *msg) {
    if (!err_buf || err_buf_len == 0) {
        return;
    }
    if (!msg) {
        err_buf[0] = '\0';
        return;
    }
    strncpy(err_buf, msg, err_buf_len - 1);
    err_buf[err_buf_len - 1] = '\0';
}

// Returns:
//   0 = authenticated (Touch ID / Apple Watch / macOS login password)
//   1 = authentication denied / failed
//   2 = LocalAuthentication policy unavailable (e.g., headless session without Aqua XPC)
//   3 = authentication cancelled by user / system / app (LAErrorUserCancel/SystemCancel/AppCancel)
//   4 = authentication timed out waiting for user (dispatch_semaphore_wait expired)
int phone_mcp_macos_authenticate_with_timeout(
    const char *reason,
    int timeout_secs,
    char *err_buf,
    size_t err_buf_len
) {
    @autoreleasepool {
        if (err_buf && err_buf_len > 0) {
            err_buf[0] = '\0';
        }
        if (timeout_secs <= 0) {
            timeout_secs = 60;
        }
        LAContext *ctx = [[LAContext alloc] init];
        ctx.localizedFallbackTitle = @"Use Password";
        // Always require a fresh interactive evaluation; never reuse a prior Touch ID unlock.
        ctx.touchIDAuthenticationAllowableReuseDuration = 0.0;

        NSError *canErr = nil;
        if (![ctx canEvaluatePolicy:LAPolicyDeviceOwnerAuthentication error:&canErr]) {
            copy_err_msg(err_buf, err_buf_len, canErr ? canErr.localizedDescription.UTF8String : NULL);
            return 2;
        }

        NSString *nsReason = reason
            ? [NSString stringWithUTF8String:reason]
            : @"Authorize Phone MCP /mcp/act session";
        if (!nsReason || nsReason.length == 0) {
            nsReason = @"Authorize Phone MCP /mcp/act session";
        }

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block int result = 1;
        __block NSString *errMsg = nil;

        [ctx evaluatePolicy:LAPolicyDeviceOwnerAuthentication
            localizedReason:nsReason
                      reply:^(BOOL success, NSError * _Nullable error) {
            if (success) {
                result = 0;
            } else {
                if (error &&
                    [error.domain isEqualToString:LAErrorDomain] &&
                    (error.code == LAErrorUserCancel ||
                     error.code == LAErrorSystemCancel ||
                     error.code == LAErrorAppCancel)) {
                    result = 3;
                } else {
                    result = 1;
                }
                if (error) {
                    errMsg = error.localizedDescription;
                }
            }
            dispatch_semaphore_signal(sem);
        }];

        dispatch_time_t timeout = dispatch_time(
            DISPATCH_TIME_NOW,
            (int64_t)((int64_t)timeout_secs * NSEC_PER_SEC)
        );
        if (dispatch_semaphore_wait(sem, timeout) != 0) {
            [ctx invalidate];
            copy_err_msg(err_buf, err_buf_len, "LocalAuthentication prompt timed out");
            return 4;
        }

        if (result != 0 && errMsg) {
            copy_err_msg(err_buf, err_buf_len, errMsg.UTF8String);
        }
        return result;
    }
}

int phone_mcp_macos_authenticate(const char *reason, char *err_buf, size_t err_buf_len) {
    return phone_mcp_macos_authenticate_with_timeout(reason, 60, err_buf, err_buf_len);
}
