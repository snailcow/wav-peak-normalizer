# wav-peak-normalizer
Normalize .WAV files by bringing the maximum decibel peak of the file to a set value. 


WAV Peak Normalizer
===================
Plain whole-file volume change (one constant gain, no compression) so each file's
peak lands at the target level (-1 to -20 dBFS, default -10).
Results go to  <folder of original>/normalized/<name>-N.wav . Originals are never touched.
Everything is local: no network calls, no telemetry.


EXECUTE
===================
To set as an executable, right-click wav-peak-normalizer and select "Properties". Select the "Permissions" tab and check "Allow executing file as a program". Click and open wav-peak-normalizer to run. 

Execute by the terminal:

Run:      chmod +x wav-peak-normalizer && ./wav-peak-normalizer
          (optional: ./wav-peak-normalizer file1.wav folder/ ...  to queue files at launch)
No GUI:   ./wav-peak-normalizer --cli -10 file1.wav file2.wav   (overwrites without asking)


NOTES
===================
The prebuilt binary needs glibc 2.39 (Linux Mint 22 or newer). On older Mint, build it:
  sudo apt install build-essential pkg-config libgtk-3-dev curl
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh     (then restart the terminal)
  tar xzf wav-peak-normalizer-source.tar.gz && cd wav-normalizer
  cargo build --release          ->  target/release/wav-peak-normalizer


SCRIPT ACTIONS ON YOUR COMPUTER
===================

1. The progam will create "wav-peak-normalizer-settings.txt" in the program folder next to the program. The text file only records the decibel target level to remember for the next load. 

2. A folder will be created for the normalized audio files. The folder is created at the location of the original files. A file at /home/user/project1/audio1.wav will create the folder /home/user/project1/normalized/audio1-N.wav. No other files or folders are created. 



