# Separate cold executable startup from supervisor execution

The real supervisor suite twice failed immediately after linking a fresh Debug helper, while later runs passed. The failed cases exceeded the existing five-second completion or marker deadline. Increasing those functional deadlines would hide a runtime regression if one were present, so the stalled processes were sampled before cleanup.

## Captured evidence

A fresh copy of the 379 MB Debug helper was launched twelve times concurrently through its private supervisor mode. Each invocation retained its own control writer and ran a harmless shell that wrote a marker, printed `out`, and exited with status 7. All twelve eventually returned the expected output and status; their first observed markers appeared 7.48–8.40 seconds after launch.

Two owned supervisor PIDs were sampled while stalled. Both samples contained only `_dyld_start + 0`, a 112 KB physical footprint, and no available binary image descriptions. They had not entered Rust `main`, the control reader, or the target-spawn code. This establishes a pre-main cold-loading delay; it does not identify the kernel or loader's underlying reason.

The preserved local evidence is:

- `/private/tmp/rupu-cold-supervisor-70kweek4/result.json`
- `/private/tmp/rupu-cold-supervisor-70kweek4/sample-30864.txt`
- `/private/tmp/rupu-cold-supervisor-70kweek4/sample-30865.txt`

## Test boundary

The real-binary tests now perform one startup qualification per test process, using the same private supervisor path with `/usr/bin/true`, a held-open control pipe, and a separate twenty-second bound. The elapsed time and exit status are written to the test log. Failure to start within that bound fails qualification; it is not retried until it becomes green.

After qualification, the existing three- and five-second functional deadlines remain unchanged. There is no production warm-up and no production timeout change. Production starts this same executable as the worker before the worker launches command supervisors; the test previously launched many copies of a freshly linked executable as its first use.

These Debug cold-start measurements are not Release performance acceptance. Release startup, command latency, cancellation, and group containment require their own artifact-qualified checks.
