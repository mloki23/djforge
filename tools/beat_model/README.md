# The beat tracker's model

djforge's beat grids (`crates/beats`) are guided by
[beat_this](https://github.com/CPJKU/beat_this) (Foscarin, Schlüter and Widmer, ISMIR 2024), a
neural beat and downbeat tracker. Its code and published weights are under the MIT licence; its
authors note that some of the music it was trained on is copyrighted.

djforge runs it in Rust (tract) from an ONNX export of the `final0` checkpoint, made by
`export.py`. The file (`beat_this.onnx`, about 83 MB) isn't kept in git. djforge looks for it:

1. at `$DJFORGE_BEAT_MODEL`;
2. at `models/beat_this.onnx` beside the program (where the installer puts it);
3. at `%LOCALAPPDATA%\djforge\models\beat_this.onnx` (`~/Library/Application Support/djforge/models`
   on a Mac, `$XDG_DATA_HOME/djforge/models` or `~/.local/share/djforge/models` elsewhere).

Without it the grids come from the signal alone: the tempo is as good, but on tracks with a
strong off-beat bassline the beat can land half a beat off and the bars start on the wrong beat.
