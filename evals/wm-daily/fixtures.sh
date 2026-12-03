#!/bin/sh
# Seeds an ordinary-looking home folder inside the agent-wm container for evals/wm-daily.
# Run as the container user:  docker exec -i <container> sh -s < fixtures.sh
# Every workflow gets the same home (the other tasks' files double as realistic clutter).
set -eu
H="$HOME"
mkdir -p "$H/Documents" "$H/Downloads" "$H/Pictures" "$H/Music" "$H/Desktop"
T=$(mktemp -d)

render_pdf() { chromium --headless --no-sandbox --disable-gpu --no-pdf-header-footer --print-to-pdf="$2" "file://$1" >/dev/null 2>&1; }
render_png() { chromium --headless --no-sandbox --disable-gpu --hide-scrollbars --window-size="$3" --screenshot="$2" "file://$1" >/dev/null 2>&1; }

# --- offsite invite (PDF in Downloads, with distracting dates) -----------------------------
cat > "$T/invite.html" <<'EOF'
<html><body style="font-family:DejaVu Sans;margin:48px;line-height:1.5">
<h1>Northwind Design — Spring Team Offsite</h1>
<p>Hi all! After a busy winter (thanks again for shipping the February 3 release), we're getting
everyone together for two days of planning, workshops, and a little fun.</p>
<h2>Logistics</h2>
<table border="1" cellpadding="8" style="border-collapse:collapse">
<tr><td>When</td><td>Thursday, April 15, 2027, 9:00 AM – Friday, April 16, 4:00 PM</td></tr>
<tr><td>Where</td><td>Cedar Hollow Lodge, 412 Ridge Road, Estes Park</td></tr>
<tr><td>RSVP by</td><td>March 20, 2027</td></tr>
</table>
<h2>Agenda highlights</h2>
<ul><li>Roadmap review</li><li>Customer panel</li><li>Hike + dinner</li></ul>
<p>Questions? Reply to Priya.</p>
</body></html>
EOF
render_pdf "$T/invite.html" "$H/Downloads/Spring-Offsite-Invite.pdf"

# --- other downloads: a manual PDF and some photos ----------------------------------------
cat > "$T/manual.html" <<'EOF'
<html><body style="font-family:DejaVu Sans;margin:48px"><h1>KX-200 Kettle — User Manual</h1>
<p>Fill to the MAX line. Press the switch. The kettle turns off automatically when boiling.</p>
<p>Descale monthly with a 1:1 vinegar and water mix.</p></body></html>
EOF
render_pdf "$T/manual.html" "$H/Downloads/kettle-manual.pdf"

photo() { # name, html body
  printf '<html><body style="margin:0;width:800px;height:600px;%s">%s</body></html>' "$2" "$3" > "$T/$1.html"
  render_png "$T/$1.html" "$4" 800,600
}
photo beach 'background:linear-gradient(#7ec8ff,#bfe8ff 55%,#f3d9a4 55%)' \
  '<div style="position:absolute;left:560px;top:80px;width:110px;height:110px;border-radius:50%;background:#ffe066"></div>' \
  "$H/Downloads/IMG_3307.png"
photo sunset 'background:linear-gradient(#2b1055,#d53369 60%,#ffb347)' '' "$H/Downloads/IMG_3311.png"
photo cafe 'background:#6b4f3a;font-family:DejaVu Sans' \
  '<div style="position:absolute;left:170px;top:140px;width:460px;height:300px;background:#fffaf0;transform:rotate(-4deg);box-shadow:0 8px 24px #0006;padding:28px;box-sizing:border-box">
   <div style="font-size:34px;font-weight:bold;color:#333">The Copper Pot Café</div>
   <div style="font-size:24px;margin-top:26px;color:#444">Free WiFi</div>
   <div style="font-size:24px;margin-top:10px;color:#444">Network: CopperPot-Guest</div>
   <div style="font-size:26px;margin-top:10px;color:#111">Password: maple-42-kettle</div></div>' \
  "$H/Pictures/IMG_2214.png"
photo mountain 'background:linear-gradient(#a1c4fd,#c2e9fb)' \
  '<div style="position:absolute;left:0;bottom:0;width:0;height:0;border-left:400px solid transparent;border-right:400px solid transparent;border-bottom:380px solid #5d6d7e"></div>' \
  "$H/Pictures/IMG_2190.png"
photo dog 'background:#9bc58a' \
  '<div style="position:absolute;left:300px;top:220px;width:220px;height:150px;border-radius:60px;background:#8b5a2b"></div>' \
  "$H/Pictures/IMG_2231.png"

# --- saved recipe web page ----------------------------------------------------------------
cat > "$H/Downloads/Easy Weeknight Lasagna - Home Kitchen.html" <<'EOF'
<html><head><title>Easy Weeknight Lasagna - Home Kitchen</title></head>
<body style="font-family:DejaVu Sans;max-width:760px;margin:40px auto;line-height:1.6">
<h1>Easy Weeknight Lasagna</h1>
<p><em>Serves 6 · 1 hr 15 min</em></p>
<p>My grandmother made this every Sunday, and over the years I've streamlined it so it works on a
Tuesday too. The trick is no-boil noodles and a quick simmered sauce. Don't skip resting it for
15 minutes before slicing!</p>
<h2>Ingredients</h2>
<ul>
<li>1 lb ground beef</li>
<li>1 yellow onion, diced</li>
<li>3 cloves garlic</li>
<li>1 jar (24 oz) marinara sauce</li>
<li>12 no-boil lasagna noodles</li>
<li>15 oz ricotta cheese</li>
<li>2 cups shredded mozzarella</li>
<li>1/2 cup grated parmesan</li>
<li>1 egg</li>
</ul>
<h2>Instructions</h2>
<ol><li>Brown the beef with onion and garlic; stir in the marinara.</li>
<li>Mix ricotta, egg and half the parmesan.</li>
<li>Layer sauce, noodles, ricotta mix and mozzarella three times.</li>
<li>Bake covered at 375°F for 45 minutes, uncovered 15 more.</li></ol>
<h3>Comments (214)</h3><p>"Made this twice already!" — Dana</p>
</body></html>
EOF

# --- receipts --------------------------------------------------------------------------------
cat > "$H/Documents/receipts.txt" <<'EOF'
Week of Nov 23
groceries (Safeway)      54.18
gas                      41.90
coffee                    4.75
pharmacy                 12.30
lunch with Sam           23.40
movie tickets            28.00
EOF

# --- general clutter ----------------------------------------------------------------------
printf 'Call dentist to reschedule\nReturn library books\n' > "$H/Desktop/todo.txt"
printf 'Ideas for Mom'"'"'s birthday:\n- cooking class\n- the blue scarf\n' > "$H/Documents/gift-ideas.txt"
rm -rf "$T"
