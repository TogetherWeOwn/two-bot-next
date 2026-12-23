FROM python:3.12-slim-bookworm
RUN pip install --no-cache-dir cryptography==46.0.3
COPY fake_discord.py /
ENTRYPOINT ["python", "/fake_discord.py"]
