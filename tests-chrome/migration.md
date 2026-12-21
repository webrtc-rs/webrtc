# Legacy test migration

Eight integration files in `tests/` drove a sansio `rtc` peer against the async `webrtc` peer. Each is replaced by a case with Chrome as the remote peer. Tests in `tests/` that pair two async peers, or need no remote peer, stay where they are.

| Original test | Replacement | Evidence |
| --- | --- | --- |
| `data_channels_interop::test_data_channels_webrtc_to_rtc` | `chrome_data_channels::webrtc_creates_channel` | webrtc offers and creates the channel. Chrome sees its label and the exact message; webrtc gets the echo. |
| `data_channels_create_interop::test_data_channels_create_rtc_to_webrtc` | `chrome_data_channels::chrome_creates_channel` | Chrome offers and creates the channel. webrtc sees its label, gets the message and Chrome gets the echo. |
| `data_channels_close_by_rtc_interop::test_data_channels_close_interop_by_rtc_interop` | `chrome_data_channels::chrome_closes_channel` | Chrome sends five numbered messages and closes. webrtc receives them in order, then one close. |
| `data_channels_close_by_webrtc_interop::test_data_channel_close_by_webrtc_interop` | `chrome_data_channels::webrtc_closes_channel` | webrtc sends five numbered messages and closes. Chrome receives them in order and one close event, and stays connected. |
| `ice_restart_by_rtc_interop::test_ice_restart_by_rtc_interop` | `chrome_ice_restart::chrome_restarts_ice` | Echo before the restart. Chrome restarts; both ufrags change, Chrome's transport reports its new ufrag, and the echo works again with webrtc connected. |
| `ice_restart_by_webrtc_interop::test_ice_restart_by_webrtc_interop` | `chrome_ice_restart::webrtc_restarts_ice` | The same with webrtc offering `ice_restart: true`. |
| `simulcast_rtc_to_webrtc_interop::test_simulcast_rtc_to_webrtc` | `chrome_media::simulcast_from_chrome` | Chrome sends low/mid/high rids. The answer accepts simulcast, each rid opens on the SSRC Chrome reports, with at least 20 packets each. |
| `on_track_codings_ready::test_on_track_exposes_ssrcs_and_codec_immediately` | `chrome_media::on_track_exposes_ssrcs_and_codec` | Inside `on_track`, SSRCs equal Chrome's outbound SSRC, the codec is VP8 and there is one coding; 30 RTP packets follow on that SSRC. |

Differences from the old peer: Chrome picks its own SSRCs, so cases compare against Chrome's stats instead of fixed values. A data channel closed by the remote side reports `ErrDataChannelClosed` from `ready_state()`, as documented, so the close cases check the close event instead.
