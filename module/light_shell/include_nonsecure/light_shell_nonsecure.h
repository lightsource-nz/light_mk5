// Included ahead of every C source of a TrustZone image's Non-secure half
// (cmake/LightTrustZone.cmake): the platform settings that are function-like macros, which a
// build system cannot pass on a compiler command line.
#pragma once

//   the inter-core FIFO of this world raises its own interrupt, not the Secure FIFO's; the SDK's
// multicore lockout waits on whichever this names, and on the Secure one it would wait forever
#define SIO_FIFO_IRQ_NUM(core) SIO_IRQ_FIFO_NS
