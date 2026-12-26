import { useCallback, useState } from 'react'
import * as api from './api'
import { Arn, Browse, Code, Dialog, day, message, open, size, usePoll } from './ui'

export const Ecr = ({ name }: { name: string }) => (
  <Browse title="Repositories" path="ecr" chosen={name} list={api.listRepositories} idOf={r => r.repositoryName} label={r => r.repositoryName}
    create="Create repository" onCreate={(close, reload) => <Create onClose={close} onDone={n => { reload(); open('ecr', n) }} />} empty="No repositories yet. A repository holds the versions of one container image.">
    {(r, reload) => <View r={r} reload={reload} />}
  </Browse>
)

function Create({ onClose, onDone }: { onClose: () => void; onDone: (name: string) => void }) {
  const [name, setName] = useState('')
  return (
    <Dialog title="Create repository" action="Create repository" onClose={onClose} onSubmit={async () => { await api.createRepository(name); onDone(name) }}>
      <label>Name<input autoFocus required pattern="[a-z0-9]+([._\-\/][a-z0-9]+)*" minLength={2} title="Small letters, numbers, and . _ - / between them" value={name} onChange={e => setName(e.target.value)} placeholder="shop" /></label>
    </Dialog>
  )
}

function View({ r, reload }: { r: api.Repository; reload: () => void }) {
  const [images, setImages] = useState<api.Image[] | null>(null)
  const [error, setError] = useState('')
  const [deleting, setDeleting] = useState(false)
  const load = useCallback(() => { api.listImages(r.repositoryName).then(i => { setImages(i); setError('') }, e => setError(message(e))) }, [r.repositoryName])
  usePoll(load)
  const host = r.repositoryUri.split('/')[0]
  return (
    <section className="agent" aria-label={r.repositoryName}>
      <header>
        <div><h2>{r.repositoryName}</h2><Arn text={r.repositoryArn} /></div>
        <button className="remove" onClick={() => setDeleting(true)}>Delete</button>
      </header>
      {error && <p className="error" role="alert">{error}</p>}
      <h3>Images</h3>
      {images?.length === 0 && <p className="hint">None yet. Push one with the commands below.</p>}
      {!!images?.length && <div className="scrollx"><table className="plain"><thead><tr><th>Tags</th><th>Digest</th><th>Size</th><th>Pushed</th></tr></thead>
        <tbody>{images.map(i => <tr key={i.imageDigest}><td>{i.imageTags?.join(', ') ?? 'none'}</td><td title={i.imageDigest}>{i.imageDigest.slice(7, 19)}</td><td>{size(i.imageSizeInBytes ?? 0)}</td><td>{day(i.imagePushedAt)}</td></tr>)}</tbody></table></div>}
      <h3>Push an image</h3>
      <Code aria-label="Commands to push an image" text={`docker login -u AWS -p test ${host}\ndocker build -t ${r.repositoryUri}:latest .\ndocker push ${r.repositoryUri}:latest`} />
      {deleting && <Dialog danger title={`Delete ${r.repositoryName}?`} action="Delete repository" onClose={() => setDeleting(false)} onSubmit={async () => { await api.deleteRepository(r.repositoryName); setDeleting(false); reload() }}><p>All images in it are deleted too.</p></Dialog>}
    </section>
  )
}
