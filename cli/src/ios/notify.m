// Sets the notification permission of one app in the simulator this runs in, at once and without a restart:
// notify <bundle id> <1 deny | 2 allow>. iOS keeps it in BulletinBoard, outside the database simctl writes to, and
// only a caller with the entitlement in notify.plist may change it. It cannot go back to "not asked".
#import <Foundation/Foundation.h>
#import <dlfcn.h>
@interface NSObject (BulletinBoard)
+ (id)defaultSectionInfoForType:(NSInteger)type;
- (id)sectionInfoForSectionID:(NSString *)app;
- (void)setSectionInfo:(id)info forSectionID:(NSString *)app;
- (void)setSectionID:(NSString *)app;
- (void)setAuthorizationStatus:(NSInteger)status;
- (NSInteger)authorizationStatus;
- (id)sectionInfoSettings;
- (void)setAllowsNotifications:(BOOL)on;
- (void)setPushSettings:(NSUInteger)settings;
- (void)setAlertType:(NSUInteger)type;
@end
int main(int argc, char **argv) {
    @autoreleasepool {
        dlopen("/System/Library/PrivateFrameworks/BulletinBoard.framework/BulletinBoard", RTLD_NOW);
        id gateway = [NSClassFromString(@"BBSettingsGateway") new];
        if (argc < 3 || !gateway) return 2;
        NSString *app = @(argv[1]);
        NSInteger status = atoi(argv[2]);
        id info = [gateway sectionInfoForSectionID:app];
        if (!info) {
            info = [NSClassFromString(@"BBSectionInfo") defaultSectionInfoForType:0];
            [info setSectionID:app];
        }
        [info setAuthorizationStatus:status];
        [info setAllowsNotifications:status == 2];
        [gateway setSectionInfo:info forSectionID:app];
        NSInteger now = -1;
        for (int i = 0; i < 40 && now != status; i++) {
            [NSThread sleepForTimeInterval:0.05];
            now = [[[gateway sectionInfoForSectionID:app] sectionInfoSettings] authorizationStatus];
        }
        if (now != status) fprintf(stderr, "the simulator kept its answer about notifications (%ld)\n", (long)now);
        return now != status;
    }
}
