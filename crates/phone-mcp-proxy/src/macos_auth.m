#import <Foundation/Foundation.h>
#import <LocalAuthentication/LocalAuthentication.h>
#include <stddef.h>
#include <string.h>

// Returns:
//   0 = authenticated (Touch ID / Apple Watch / macOS login password)
//   1 = authentication denied / cancelled / timed out
//   2 = LocalAuthentication policy unavailable (e.g., headless session without Aqua XPC)
int phone_mcp_macos_authenticate(const char *reason, char *err_buf, size_t err_buf_len) {
    @autoreleasepool {
        if (err_buf && err_buf_len > 0) {
            err_buf[0] = '\0';
        }
        LAContext *ctx = [[LAContext alloc] init];
        ctx.localizedFallbackTitle = @"Use Password";

        NSError *canErr = nil;
        if (![ctx canEvaluatePolicy:LAPolicyDeviceOwnerAuthentication error:&canErr]) {
            if (err_buf && err_buf_len > 0 && canErr) {
                strncpy(err_buf, canErr.localizedDescription.UTF8String, err_buf_len - 1);
                err_buf[err_buf_len - 1] = '\0';
            }
            return 2;
        }

        NSString *nsReason = reason
            ? [NSString stringWithUTF8String:reason]
            : @"Authorize Phone MCP /mcp/act session";

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block int result = 1;
        __block NSString *errMsg = nil;

        [ctx evaluatePolicy:LAPolicyDeviceOwnerAuthentication
            localizedReason:nsReason
                      reply:^(BOOL success, NSError * _Nullable error) {
            if (success) {
                result = 0;
            } else {
                result = 1;
                if (error) {
                    errMsg = error.localizedDescription;
                }
            }
            dispatch_semaphore_signal(sem);
        }];

        dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(60 * NSEC_PER_SEC));
        if (dispatch_semaphore_wait(sem, timeout) != 0) {
            [ctx invalidate];
            if (err_buf && err_buf_len > 0) {
                strncpy(err_buf, "LocalAuthentication prompt timed out after 60s", err_buf_len - 1);
                err_buf[err_buf_len - 1] = '\0';
            }
            return 1;
        }

        if (result != 0 && err_buf && err_buf_len > 0 && errMsg) {
            strncpy(err_buf, errMsg.UTF8String, err_buf_len - 1);
            err_buf[err_buf_len - 1] = '\0';
        }
        return result;
    }
}
