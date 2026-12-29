// Runs inside a simulator. Prints the phone number of the owner's contact card; given a number, saves it there first.
#import <Contacts/Contacts.h>

@interface CNContactStore (Owner)
- (CNContact *)_crossPlatformUnifiedMeContactWithKeysToFetch:(NSArray *)keys error:(NSError **)error;
- (BOOL)setMeContact:(CNContact *)contact error:(NSError **)error;
@end

static int fail(NSError *error) {
    fprintf(stderr, "%s\n", error.localizedDescription.UTF8String ?: "the contacts did not answer");
    return 1;
}

int main(int argc, char **argv) {
    @autoreleasepool {
        CNContactStore *store = [CNContactStore new];
        NSArray *keys = @[CNContactPhoneNumbersKey];
        NSError *error = nil;
        CNContact *card = [store _crossPlatformUnifiedMeContactWithKeysToFetch:keys error:&error];
        // A phone without a card may call that an error.
        if (!card && error && error.code != CNErrorCodeRecordDoesNotExist) return fail(error);
        if (argc > 1) {
            CNMutableContact *edited = card ? [card mutableCopy] : [CNMutableContact new];
            CNPhoneNumber *number = [CNPhoneNumber phoneNumberWithStringValue:@(argv[1])];
            edited.phoneNumbers = @[[CNLabeledValue labeledValueWithLabel:CNLabelPhoneNumberMobile value:number]];
            CNSaveRequest *save = [CNSaveRequest new];
            if (card) [save updateContact:edited];
            else [save addContact:edited toContainerWithIdentifier:nil];
            error = nil;
            if (![store executeSaveRequest:save error:&error]) return fail(error);
            if (!card && ![store setMeContact:edited error:&error]) return fail(error);
            card = [store _crossPlatformUnifiedMeContactWithKeysToFetch:keys error:&error];
        }
        puts(card.phoneNumbers.firstObject.value.stringValue.UTF8String ?: "");
    }
    return 0;
}
