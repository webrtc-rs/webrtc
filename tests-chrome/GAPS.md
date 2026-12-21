# Browser coverage gaps

Local tracking records for the webrtc maintainers. Review by 2027-03-21. Update the manifest when retiring a gap or documenting a new review.

## hevc

Positive H.265 playback and recording need a Chrome host with hardware support. Portable runs check refusal when unavailable.

## passive-tcp

Chrome cannot act as the passive ICE-TCP peer. The active offer has native evidence only.

## offer-file

Offer-first data-channels-create reads the answer file before Chrome can produce it. Stdin is covered.

## stress-drain

The naive sender with drain checks can hang on small transfers. The combined option is not exercised.

## feedback

The receive-only RTCP demo cannot trigger browser PLI or FIR. Verify the report path only.
