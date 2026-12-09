Added `DownloadOptions::preserve_prepared_target_clock`: flashing skips its reset and halt, and the core must already be halted or the download fails with `FlashError::PreparedTargetNotHalted`.
