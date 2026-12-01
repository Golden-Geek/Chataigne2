/*
 * DMX functions for USB, Art-Net and sACN output (call them on local):
 *   local.setChannel(channel, value)
 *   local.setChannels(channel, { Bytes: [0, 127, 255] })
 *   local.sendFrame({ Bytes: [0, 127, 255] })
 *   local.sendFrame("[0, 127, 255]")
 *   local.blackout()
 *
 * Pass a configured universe as the final argument to target it, for example
 * local.setChannel(12, 255, 3). The default is the first configured universe
 * for Art-Net and sACN, or universe 1 for USB.
 *
 * Channels are one-based (1..512), levels are 0..255. setChannels updates a
 * contiguous range atomically in one frame; the range must fit in the universe.
 * sendFrame accepts up to 512 bytes, or an explicitly supplied JSON channel string.
 * Use the tagged Bytes form to distinguish a byte array from vector/color values.
 */
