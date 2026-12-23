# Third-party notices

No adapted third-party source or redistributed third-party binary currently requires a separate notice in this file. Rust crate dependencies ship under their own licenses.

Switchboard does not bundle speech or sound models. When you first use captions or Find moments, it downloads unmodified copies of [whisper.cpp](https://github.com/ggml-org/whisper.cpp) (MIT), OpenAI's Whisper small model (MIT), [Silero VAD](https://github.com/snakers4/silero-vad) (MIT) and Google's YAMNet (Apache 2.0). Save by voice downloads [sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx) with its keyword model (Apache 2.0) and [ONNX Runtime](https://github.com/microsoft/onnxruntime) (MIT).

Switchboard does not bundle FFmpeg. When FFmpeg isn't already on the PC, Switchboard fetches an unmodified essentials build published by gyan.dev on GitHub, which is distributed under the GPL v3 by its authors.
