## values
rift has a few core values that it strives to uphold:
- performance:
performance is key. rift aims to be as performant as possible and sacrifices are acceptable in the name of performance. this means that rift will use private apis where necessary to achieve its performance goals.
- ease of use:
i want rift to be easy to use and configure. this means that there should be minimal friction towards getting started and configuring rift. 
- stability:
breaking changes must be avoided as much as possible. any breaking change must be a semver major release and a migration path (automatic hopefully) should be provided.
- simplicity:
as rift has grown, it has inevitably taken on more features and complexity. however, rift's goal is not to be a catch all and rather just a wheels attached, performant solution to window manager/tiling on macos. this means ui components like borders will never be a builtin part of rift and will always be another installation. scope should be kept to a minimum.

## non values
- use native macos spaces:
this is impossible without disabling sip which is not something that is on the table for rift. 
- avoid using private apis:
in contrast to AeroSpace i believe that private/undocumented api's are far more stable and reliable than the public (accessibility) api. whilst rift has to make use of the ax api it tries to avoid doing so as that is blocking and detrimental to performance. also, the private api's used by rift are the basis of the accessibility api and are thus likely to not only be stable, but more performant, provided they are used correctly.
- avoid unsafe code:
rift will *try* to avoid unsafe code but the nature of an application that interfaces heavily with the operating system means that *somewhere* there will inevitably be a big, nasty, ball of unsafe code. rift will try to keep this ball as small as possible and isolate it from the rest of the codebase.
