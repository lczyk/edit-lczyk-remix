#!/usr/local/bin/busybox sh
# The first telling line of a heredoc picks the language of its body.

cat > "$1/generated.service" <<EOF
[Service]
Type=oneshot
# comment
ExecStart=/bin/sh -c 'true'

[Install]
WantedBy=multi-user.target
EOF
echo "after unit"

cat <<-'UNIT' > late.timer

	# a comment before the first section

	[Timer]
	OnBootSec=5min
	UNIT
echo "after late header"

cat <<EOF
{
  "name": "$name",
  "count": 3,
  "on": true
}
EOF
echo "after json"

curl -d @- "$url" <<JSON
{"id": 1, "tags": ["a", null]}
JSON
echo "after one-line json"

cat <<'PY' > script.py
#!/usr/bin/env python3
import sys
"""EOF"""
for x in range(3):
    print("x", x)
PY
echo "after python"

cat <<'EOF' > script.sh
#!/bin/sh
if true; then echo "$HOME"; fi
EOF
echo "after shell"

out=$(cat <<EOF
[Unit]
Description=in a substitution
EOF
)
echo "after substitution"

# Not a header, not an object.
cat <<EOF
[not] a header
[Service]
{{ template }}
EOF
cat <<EOF
EOF
echo "after plain bodies"

# A script with its own heredoc hides the outer close.
cat <<'EOF' > nested.sh
#!/bin/bash
cat <<INNER
inner text
INNER
echo "inner"
EOF
if true; then echo "still shell"; fi
cat <<EOF
[Unit]
After=network.target
EOF
echo done
