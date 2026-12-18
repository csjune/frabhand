"""Refresh federated credentials with the Google SDK, without writing a token to disk."""
# The SDK handles federated ADC flows that the native client does not implement.
# Keep this adapter optional so native credentials do not require Python or the Google SDK.
import sys

try:
    import google.auth
    from google.auth.transport.requests import Request
except ImportError:
    sys.exit(2)

try:
    credentials, _ = google.auth.load_credentials_from_file(
        sys.argv[1], scopes=["https://www.googleapis.com/auth/cloud-platform"],
    )
    credentials.refresh(Request())
    if not isinstance(credentials.token, str) or not credentials.token:
        sys.exit(1)
    sys.stdout.write(credentials.token)
except Exception:
    # SDK exceptions can contain returned credential data.
    sys.exit(1)
