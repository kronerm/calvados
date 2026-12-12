# Firmware packages by AirPods family

The model column gives Apple's asset identifier for each distribution. In an
offline comparison of 27 stock ZIPs, Calvados's Rust `Package::parse`
validated the directory and `FTAB` digest of all 19 UARP SuperBinaries.
The other eight ZIPs carry an earlier image format. These are file checks.
Bluetooth negotiation, staging and activation need separate device tests.
[Apple's model list](https://support.apple.com/en-us/109525) · [Archived build records and Apple CDN links](https://github.com/littlebyteorg/appledb/tree/d8a30b7150dea50f4ee48fef26f8a1cfc8eacdcd/osFiles/Bluetooth%20Headset%20Firmware)

| Family | Asset model(s) examined | Builds examined | Image selected by the bundle |
|---|---|---|---|
| AirPods 1 | A1523 | 6.8.8 | Addressed hex text in `Contents/Resources/B188_App.txt` |
| AirPods 2 and 3 | A2032, A2564 | 6F21 | Raw `ftab.bin`, with 38 and 43 directory entries respectively |
| AirPods 4, standard and ANC | A3053, A3056 | 9B47 | SuperBinary v3, 5 and 17 payloads respectively |
| AirPods 5, standard and Wireless Charging Case | A3532, A3440 | 9A350, 9B47 | SuperBinary v3, 5 and 17 payloads respectively |
| AirPods Pro 1 | A2084 | 2B584, 4E71, 6F21 | Raw `ftab.bin` with an embedded `case` entry in all three |
| AirPods Pro 2 Lightning | A2618 | 7B21, 9A348, 9B47 | SuperBinary v3 |
| AirPods Pro 2 USB-C earbuds and case | A3048, A2968 | 9A348 (A3048), 9B47 (both) | SuperBinary v3 |
| AirPods Pro 3 earbuds and case | A3064, A3122 | 8B34 (A3064), 9A348 and 9B47 (both) | SuperBinary v3, separate distributions for the same build |
| AirPods Max 1 Lightning and USB-C | A2096, A3184 | 6F25 (Lightning), 7E108 (USB-C) | Raw `ftab.bin` in both |
| AirPods Max 2 | A3454 | 9A348, 9B47 | SuperBinary v3 with `CTAB`, `FTAB`, `TMAP` |

## Identifying the image and the target

The earlier bundles came from `MobileAccessoryUpdate_<model>_EA` catalogs,
and the SuperBinaries from `UARP_<model>`. The sample includes dedicated
case ZIPs for A2968 and A3122. For A2190 (Pro 1) and A2700 (Pro 2 Lightning),
the archived build records examined gave no separate case ZIP.

- On AirPods 1 build 6.8.8, the bundle plist names `B188_App` and the
  resource has the extension `.txt`. The SHA-1 in `Hash.txt` matches the
  606,208 **decoded** image bytes. On AirPods 2/3 and Pro 1, the selected
  file already has the `rkosftab` magic at +0x20. All three include a
  lower-case `case` entry. In the three Pro 1 builds this entry stayed at
  295,329 bytes while its digest changed each time. This establishes that
  Apple shipped case data alongside the earbud image. The transfer route
  to the A2190 case remains unverified.
- AirPods 4 and 5 retain older model names in their case telemetry maps.
  On 9B47 the A3058 map lists A3530 in `AppleModelNumbers`, and the A3059
  map lists A3529. Comparing the two standard editions across generations
  gives three identical payloads out of five. Comparing the ANC and
  Wireless Charging Case editions gives 15 out of 17. In each comparison
  only `FTAB` and the earbud `TMAP` differ. Choose the distribution by the
  accessory's catalog identity. The shared map describes case telemetry.
- Max 1 Lightning and USB-C both report product type `iProd8,6`, board
  `b515ap` and chip ID `0x2002` in the builds tested. The outer
  `CFBundleIdentifier` distinguishes A2096 from A3184. Only the USB-C
  image in this pair has the 32,032-byte `pdfw` entry, named
  `Ap,PowerDeliveryFirmware` in its manifest. [Lightning catalog](https://mesu.apple.com/assets/macos/com_apple_MobileAsset_MobileAccessoryUpdate_A2096_EA/com_apple_MobileAsset_MobileAccessoryUpdate_A2096_EA.xml) · [USB-C catalog](https://mesu.apple.com/assets/macos/com_apple_MobileAsset_MobileAccessoryUpdate_A3184_EA/com_apple_MobileAsset_MobileAccessoryUpdate_A3184_EA.xml)

## Reconstructing FTAB from CTAB

All 13 images in the sample that carried a `CTAB` reconstructed their
companion `FTAB` byte for byte. They cover Pro 2 Lightning and USB-C,
Pro 3, and Max 2. All six AirPods 4 and 5 images carried `FTAB`
without a `CTAB`.

Each `CTAB` metadata TLV of type `0xCCD28113` contains a ten-byte
descriptor. The same ten bytes occur in the data stream immediately
before the corresponding stored block. The fields below are big-endian.
Offsets are relative to the start of the descriptor.

| Offset | Width | Meaning in these packages |
|---|---|---|
| 0 | u16 | Mode 0 copies the stored bytes. Mode 1 decodes an LZBitmapFast2 block. |
| 2 | u32 | Output offset in the reconstructed `FTAB` |
| 6 | u16 | Stored byte count after the descriptor |
| 8 | u16 | Decoded byte count |

For each block, match the inline descriptor to its metadata copy and
check that the decoded length and destination range agree. The ranges
were contiguous. Metadata `0xCCD28119` gives the final length and
`0xCCD28107` gives the SHA-256 of the **reconstructed** table. On Max 2
9B47, 33 stored blocks and 473 compressed blocks produced 8,282,112
bytes with SHA-256 `a4404cf49113a432461596b31092da5d07c9b9d88c09343b5b2cc38e504f4b26`.
The archive trailer names `LZBitmapFast2`. Verification used
`lzbitmap_decode_buffer` with `LZBITMAP_FAST_2`. This offline
reconstruction does not establish which payload a headset requests.
[Decoder revision used for the comparison](https://github.com/retrowave3/apple-compressions/blob/6d97f1ab520821b4d326139fdf48b658f96ee5b9/lzbitmap.c)
