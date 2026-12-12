"""Install optional pre-approved libraries into pinned runtime images, outside app builds."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

def install(source,images,node_dir):
    for lang,profile in [('python','flask'),('node','express')]:
        with tempfile.TemporaryDirectory() as work:
            folder=Path(work)
            env=dict(os.environ,DOCKER_BUILDKIT='0')
            if lang=='python':
                subprocess.run([sys.executable,'-m','pip','--isolated','install','--disable-pip-version-check',
                    '--index-url','https://pypi.org/simple','--platform','manylinux2014_x86_64',
                    '--platform','manylinux_2_28_x86_64','--python-version','3.12','--implementation','cp','--abi','cp312',
                    '--only-binary=:all:','--no-deps','--no-compile','--require-hashes','--target',folder/'lib',
                    '-r',source/lang/'requirements.txt'],check=True)
                layers='COPY lib/ /opt/studio/lib/\nENV PYTHONPATH=/opt/studio/lib'
            else:
                for file in ('package.json','package-lock.json'):shutil.copy2(source/lang/file,folder/file)
                env.update(PATH=str(node_dir)+':'+env['PATH'],npm_config_userconfig='/dev/null')
                subprocess.run([node_dir/'npm','ci','--ignore-scripts','--no-audit','--no-fund',
                                '--registry=https://registry.npmjs.org'],cwd=folder,env=env,check=True)
                # Docker's COPY places the package tree where both ESM and CommonJS resolve it from /app.
                layers='COPY node_modules/ /node_modules/'
            (folder/'Dockerfile').write_text(f'FROM samos-studio-base:{lang}\n{layers}\n')
            tag='samos-studio-base:'+profile
            subprocess.run(['docker','build','--network=none','--pull=false','-t',tag,'.'],cwd=folder,env=env,check=True)
            images[profile]=subprocess.check_output(['docker','image','inspect','--format','{{.Id}}',tag],text=True).strip()
    return images
