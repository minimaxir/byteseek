# Render from the repository root with: python demo/render.py demo/report.tape
Output demo/report.gif
Source demo/setup.tape

Hide
Type "cd ../realworld && clear"
Enter
Sleep 300ms
Show

Type `byteseek --report=files,compare --top 6 -e 'unwrap\(\)' -e 'expect\(' -e 'panic!' axum/src`
Enter
Sleep 1500ms
Type `byteseek '--report=values=$..reason,paths' '$..reason' pods.json`
Enter
Sleep 1500ms
Screenshot docs/report.png
Sleep 500ms
