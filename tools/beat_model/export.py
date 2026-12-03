"""Exports a beat_this checkpoint (CPJKU; MIT licence, code and weights) to ONNX for djforge's
built-in beat grids (crates/beats): `final0` by default (what djforge ships), or the one named.
(`small0` is ten times lighter but only half as quick on the CPU, and on a DJ's 161 tracks it put
12 more beats and 12 more bars' starts off a reference grid.)

    pip install beat_this onnx onnxruntime    # in any Python with PyTorch
    python tools/beat_model/export.py beat_this.onnx [final0|small0]

The network takes a log-mel spectrogram chunk (1, frames, 128) and gives the beat and downbeat
logits (1, frames). The export is checked against PyTorch at two lengths before it is kept.
"""

import sys

import numpy as np
import torch
from beat_this.inference import load_model


class Logits(torch.nn.Module):
    def __init__(self, model):
        super().__init__()
        self.model = model

    def forward(self, spect):
        out = self.model(spect)
        return out["beat"], out["downbeat"]


def main(out_path: str, checkpoint: str) -> None:
    net = Logits(load_model(checkpoint, "cpu")).eval()
    with torch.no_grad():
        torch.onnx.export(
            net,
            (torch.randn(1, 1500, 128),),
            out_path,
            input_names=["spect"],
            output_names=["beat", "downbeat"],
            dynamic_axes={"spect": {1: "time"}, "beat": {1: "time"}, "downbeat": {1: "time"}},
            opset_version=17,
            dynamo=False,
        )
    import onnxruntime

    session = onnxruntime.InferenceSession(out_path)
    for frames in (1500, 700):
        x = torch.randn(1, frames, 128).abs()
        with torch.no_grad():
            want_beat, want_down = net(x)
        beat, down = session.run(None, {"spect": x.numpy()})
        worst = max(float(np.abs(beat - want_beat.numpy()).max()), float(np.abs(down - want_down.numpy()).max()))
        if worst > 1e-3:
            sys.exit(f"the export differs from PyTorch by {worst} at {frames} frames")
    print(f"wrote {out_path}")


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "beat_this.onnx", sys.argv[2] if len(sys.argv) > 2 else "final0")
